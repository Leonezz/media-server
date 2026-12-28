//! One admission order for protocol adapters and established connections.
use std::{sync::Arc, time::Duration};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use sha2::{Digest, Sha256};
use tokio::{sync::Semaphore, time::Instant};
use uuid::Uuid;

use stream_types::{LayerSelection, MAX_STREAM_SEGMENT_BYTES, PlaybackOptions, StreamIdentifier};
use utils::net::BrowserOrigins;

use super::{
    AccessPolicy, Action, Approval, AuthCredential, AuthError, AuthFuture, AuthProtocol,
    AuthRequest, AuthUnavailable, Authenticator, AuthorizedRequest, Decision, DescribeIntent,
    Grant, Identity, Intent, MOQ_YAMS_PREFIX, ManagementAction, MoqDiscoveryIntent,
    MoqObjectIntent, MoqOperation, MoqTarget, PlayIntent, PlayMulticastIntent, PolicyInput,
    PublicPlayback, PublishIntent, RequestMeta, ResourceAction, ResourceIntent, RtspRequestLine,
    Subject, policy::earliest,
};

#[derive(Debug)]
struct PublicViewer;
impl Authenticator for PublicViewer {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            let subject = match (request.meta.protocol, request.credential) {
                (_, AuthCredential::None) => Subject::Anonymous,
                (AuthProtocol::WebRtcResource, AuthCredential::Bearer(token)) => {
                    let mut secret = [0u8; 32];
                    if token.len() != 43
                        || URL_SAFE_NO_PAD.decode_slice(token, &mut secret) != Ok(secret.len())
                    {
                        return Err(AuthError::unauthorized("invalid resource proof"));
                    }
                    // SessionRoutes checks this digest against the owner of the
                    // addressed session, including during concurrent DELETEs.
                    Subject::WhepResource(Sha256::digest(secret).into())
                }
                _ => return Err(AuthError::unauthorized("unexpected credential")),
            };
            Ok(Identity {
                subject,
                expires_at: None,
            })
        })
    }
}
#[derive(Debug, Default)]
pub(super) struct LocalDevelopment {
    relay_control: bool,
}
impl LocalDevelopment {
    fn check_peer(meta: &RequestMeta) -> Result<(), AuthError> {
        if meta
            .peer_addr
            .is_none_or(|addr| !addr.ip().to_canonical().is_loopback())
        {
            return Err(AuthError::forbidden("loopback required"));
        }
        Ok(())
    }
}
impl Authenticator for LocalDevelopment {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            Self::check_peer(request.meta)?;
            if request.credential != &AuthCredential::None {
                return Err(AuthError::unauthorized("unexpected credential"));
            }
            Ok(Identity {
                subject: Subject::Internal("local-development".into()),
                expires_at: None,
            })
        })
    }
}
impl AccessPolicy for LocalDevelopment {
    fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        use ManagementAction::*;
        Ok(match input.action {
            Action::Management(CpuProfile) | Action::PlayMulticast(_) => Decision::Deny,
            Action::Management(
                CreateRelay
                | InstantiateRelay { .. }
                | StartRelay(_)
                | StopRelay(_)
                | DeleteRelay(_),
            ) if !self.relay_control => Decision::Deny,
            _ => Decision::Allow(Approval::default()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Custom,
    LocalDevelopment,
    PublicPlayback,
}

#[derive(Debug, Clone)]
pub struct AdmissionService {
    authenticator: Arc<dyn Authenticator>,
    policy: Arc<dyn AccessPolicy>,
    mode: Mode,
    browser_origins: BrowserOrigins,
    requests: Arc<Semaphore>,
    close: Arc<Semaphore>,
}
impl AdmissionService {
    pub fn new(authenticator: Arc<dyn Authenticator>, policy: Arc<dyn AccessPolicy>) -> Self {
        Self {
            authenticator,
            policy,
            mode: Mode::Custom,
            browser_origins: BrowserOrigins::Any,
            requests: Arc::new(Semaphore::new(128)),
            close: Arc::new(Semaphore::new(16)),
        }
    }
    pub fn local_development() -> Self {
        Self::local_development_with_origins("").expect("built-in development origins")
    }

    /// Local peers have no credentials. Trust only explicitly configured
    /// web frontends in addition to the local Studio dev/preview servers.
    pub fn local_development_with_origins(extra: &str) -> Result<Self, AuthError> {
        Self::local_development_with_relays(extra, false)
    }

    /// Opt-in for loopback-only operators. Public playback never grants writes.
    pub fn local_development_with_relays(
        extra: &str,
        relay_control: bool,
    ) -> Result<Self, AuthError> {
        let mut origins = Vec::new();
        for host in ["127.0.0.1", "localhost", "[::1]"] {
            for port in [5173, 4173] {
                origins.push(format!("http://{host}:{port}"));
            }
        }
        if !extra.trim().is_empty() {
            for value in extra.split(',').map(str::trim) {
                let invalid = || AuthError::forbidden("invalid browser origin");
                let url = url::Url::parse(value).map_err(|_| invalid())?;
                if !matches!(url.scheme(), "http" | "https")
                    || value.contains('*')
                    || url.origin().ascii_serialization() != value
                    || url.port() == Some(0)
                {
                    return Err(invalid());
                }
                origins.push(value.to_owned());
            }
        }
        Ok(Self {
            mode: Mode::LocalDevelopment,
            browser_origins: BrowserOrigins::Only(origins.into()),
            ..Self::new(
                Arc::new(LocalDevelopment::default()),
                Arc::new(LocalDevelopment { relay_control }),
            )
        })
    }

    pub fn is_local_development(&self) -> bool {
        self.mode == Mode::LocalDevelopment
    }

    pub fn browser_origins(&self) -> &BrowserOrigins {
        &self.browser_origins
    }
    pub fn check_listener(&self, ip: std::net::IpAddr) -> std::io::Result<()> {
        if self.mode == Mode::LocalDevelopment && !ip.to_canonical().is_loopback() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "local development requires a loopback listener",
            ));
        }
        Ok(())
    }
    pub fn public_playback(streams: Vec<PlayIntent>) -> Result<Self, AuthError> {
        if streams.is_empty() {
            return Err(AuthError::forbidden("empty allowlist"));
        }
        Ok(Self {
            mode: Mode::PublicPlayback,
            ..Self::new(Arc::new(PublicViewer), Arc::new(PublicPlayback(streams)))
        })
    }

    /// Bind a fresh owner after the anonymous play decision. The raw proof
    /// travels only in the private creation response. The stored digest has
    /// the lifetime of this session and inherits the original grant deadline.
    pub fn bind_whep_resource(
        &self,
        request: &mut AuthorizedRequest<PlayIntent>,
    ) -> Option<String> {
        if self.mode != Mode::PublicPlayback
            || request.meta.protocol != AuthProtocol::Whep
            || !Arc::ptr_eq(&self.policy, &request.policy)
            || request.grant.subject != Subject::Anonymous
            || request.grant.is_expired()
        {
            return None;
        }
        let secret = rand::random::<[u8; 32]>();
        request.grant.subject = Subject::WhepResource(Sha256::digest(secret).into());
        Some(URL_SAFE_NO_PAD.encode(secret))
    }
    /// REQUEST_UPDATE can omit the original token. Apply policy again to the
    /// selected operation with the established subject and the same expiry cap.
    /// The session owns the binding to the original track and publication.
    pub fn reauthorize_moq_play(
        &self,
        meta: &RequestMeta,
        play: &PlayIntent,
        parent: &Grant,
    ) -> Result<Grant, AuthError> {
        if !matches!(
            meta.moq.as_ref().map(|m| &m.operation),
            Some(
                MoqOperation::Subscribe { .. }
                    | MoqOperation::Fill { .. }
                    | MoqOperation::SubscribeNamespace
                    | MoqOperation::SubscribeTracks
            )
        ) {
            return Err(AuthError::forbidden("invalid MoQ update target"));
        }
        self.reauthorize_moq(meta, Action::Play(play), parent)
    }

    /// Recheck a prefix or authorize a REQUEST_UPDATE without keeping the token.
    /// A new prefix needs a fresh decision even if the subject is unchanged.
    pub fn reauthorize_moq_discovery(
        &self,
        meta: &RequestMeta,
        intent: &MoqDiscoveryIntent,
        parent: &Grant,
    ) -> Result<Grant, AuthError> {
        self.reauthorize_moq(meta, Action::MoqDiscovery(intent), parent)
    }

    /// Evaluate a new object selection (including a fill) for the same
    /// subject without retaining its credential. The session binds the parent
    /// request and generation. Each selection needs its own policy decision.
    pub fn reauthorize_moq_object(
        &self,
        meta: &RequestMeta,
        intent: &MoqObjectIntent,
        parent: &Grant,
    ) -> Result<Grant, AuthError> {
        self.reauthorize_moq(meta, Action::MoqObject(intent), parent)
    }

    /// Before exposing a candidate, check its exact name with the parent's
    /// discovery operation. Subscribe and Fill still need individual decisions.
    pub fn authorize_moq_candidate(
        &self,
        prefix_meta: &RequestMeta,
        play: &PlayIntent,
        parent: &Grant,
    ) -> Result<Grant, AuthError> {
        let denied = || AuthError::forbidden("invalid MoQ discovery candidate");
        let mut meta = prefix_meta.clone();
        let Some(MoqTarget {
            namespace,
            operation: MoqOperation::SubscribeNamespace | MoqOperation::SubscribeTracks,
        }) = meta.moq.as_mut()
        else {
            return Err(denied());
        };
        let exact = exact_moq_namespace(&play.stream);
        if exact
            .iter()
            .any(|segment| segment.len() > MAX_STREAM_SEGMENT_BYTES)
        {
            return Err(denied());
        }
        let exact = exact.map(str::to_owned);
        if namespace.len() >= exact.len() || !exact.starts_with(namespace) {
            return Err(denied());
        }
        *namespace = exact.into();
        self.reauthorize_moq_play(&meta, play, parent)
    }

    fn reauthorize_moq(
        &self,
        meta: &RequestMeta,
        action: Action<'_>,
        parent: &Grant,
    ) -> Result<Grant, AuthError> {
        if parent.protocol != meta.protocol {
            return Err(AuthError::forbidden("MoQ parent protocol changed"));
        }
        validate_moq_target(meta, action)?;
        if self.is_local_development() {
            LocalDevelopment::check_peer(meta)?;
        }
        let grant = Self::evaluate(
            &*self.policy,
            meta,
            action,
            Identity {
                subject: parent.subject.clone(),
                expires_at: parent.expires_at,
            },
        )?;
        if grant.attributes != parent.attributes {
            return Err(AuthError::forbidden("MoQ grant attributes changed"));
        }
        Ok(grant)
    }

    fn evaluate(
        policy: &dyn AccessPolicy,
        meta: &RequestMeta,
        action: Action<'_>,
        identity: Identity,
    ) -> Result<Grant, AuthError> {
        let Identity {
            subject,
            expires_at,
        } = identity;
        if expires_at.is_some_and(|t| t <= Instant::now()) {
            return Err(AuthError::unauthorized("expired identity"));
        }
        if matches!(
            action,
            Action::Management(ManagementAction::ReadNode | ManagementAction::WatchNode)
        ) && !matches!(
            subject,
            Subject::Authenticated { .. } | Subject::Internal(_)
        ) {
            return Err(AuthError::forbidden("node management identity required"));
        }
        let Decision::Allow(approval) = policy.evaluate(PolicyInput {
            meta,
            action,
            subject: &subject,
        })?
        else {
            return Err(AuthError::forbidden("denied"));
        };
        if let Some(id) = &approval.instance_id {
            use ManagementAction::*;
            if id.is_empty()
                || !matches!(
                    action,
                    Action::Management(
                        MoqEndpoint
                            | ListStreams
                            | ListSessions
                            | ReadStream(_)
                            | ReadSession(_)
                            | EventHistory
                            | LiveEvents
                    )
                )
            {
                return Err(AuthError::forbidden("action outside management scope"));
            }
        }
        let grant = Grant {
            protocol: meta.protocol,
            instance_id: approval.instance_id,
            subject,
            expires_at: earliest(expires_at, approval.expires_at),
            attributes: approval.attributes,
        };
        if grant.is_expired() {
            return Err(AuthError::forbidden("expired grant"));
        }
        Ok(grant)
    }
    /// Publishing or playing alone does not authorize disclosure of relay
    /// credentials. Reuse the verified subject and never extend its lifetime.
    pub fn ice_disclosure<T: Intent>(
        &self,
        request: &AuthorizedRequest<T>,
    ) -> Result<Grant, AuthError> {
        let stream = match (request.meta.protocol, request.payload.action()) {
            (AuthProtocol::Whip, Action::Publish(intent)) => &intent.stream,
            (AuthProtocol::Whep, Action::Play(intent)) => &intent.stream,
            _ => return Err(AuthError::forbidden("invalid ICE discovery parent")),
        };
        let discovery = super::DiscoverIce {
            stream: stream.clone(),
        };
        Self::evaluate(
            self.policy.as_ref(),
            &request.meta,
            discovery.action(),
            Identity {
                subject: request.grant.subject.clone(),
                expires_at: request.grant.expires_at,
            },
        )
    }

    /// Evaluate admission policy for a GB/T 28181 device already authenticated via SIP Digest or GB 35114.
    pub fn authorize_gb28181_publish(
        &self,
        meta: RequestMeta,
        payload: PublishIntent,
        device_id: &str,
        expires_at: Option<Instant>,
    ) -> Result<AuthorizedRequest<PublishIntent>, AuthError> {
        if meta.protocol != AuthProtocol::Gb28181 {
            return Err(AuthError::forbidden(
                "GB/T 28181 publish requires Gb28181 protocol",
            ));
        }
        if device_id.is_empty() {
            return Err(AuthError::unauthorized(
                "missing GB/T 28181 device identity",
            ));
        }
        let identity = Identity {
            subject: Subject::Authenticated {
                issuer: Arc::from("gb28181"),
                id: Arc::from(device_id),
            },
            expires_at,
        };
        let grant = Self::evaluate(self.policy.as_ref(), &meta, payload.action(), identity)?;
        Ok(AuthorizedRequest {
            meta,
            payload,
            grant,
            policy: self.policy.clone(),
        })
    }
}

impl AuthorizedRequest<ManagementAction> {
    pub fn authorize_relay_creation(
        &self,
        id: String,
        template: String,
    ) -> Result<AuthorizedRequest<ManagementAction>, AuthError> {
        if self.meta.protocol != AuthProtocol::Management
            || self.payload != ManagementAction::CreateRelay
        {
            return Err(AuthError::forbidden("invalid relay parent action"));
        }
        let payload = ManagementAction::InstantiateRelay { id, template };
        let grant = AdmissionService::evaluate(
            self.policy.as_ref(),
            &self.meta,
            payload.action(),
            Identity {
                subject: self.grant.subject.clone(),
                expires_at: self.grant.expires_at,
            },
        )?;
        Ok(AuthorizedRequest {
            meta: self.meta.clone(),
            payload,
            grant,
            policy: self.policy.clone(),
        })
    }
}

impl AuthorizedRequest<DescribeIntent> {
    /// Re-evaluate admission policy before starting or joining RTSP IP multicast delivery.
    /// Anonymous public viewers and `local-development` cannot trigger LAN multicast output.
    pub fn authorize_multicast_play(
        &self,
        stream: stream_types::StreamIdentifier,
        options: PlaybackOptions,
    ) -> Result<AuthorizedRequest<PlayMulticastIntent>, AuthError> {
        if self.meta.protocol != AuthProtocol::Rtsp {
            return Err(AuthError::forbidden("multicast requires RTSP"));
        }
        let payload = PlayMulticastIntent { stream, options };
        let grant = AdmissionService::evaluate(
            self.policy.as_ref(),
            &self.meta,
            payload.action(),
            Identity {
                subject: self.grant.subject.clone(),
                expires_at: self.grant.expires_at,
            },
        )?;
        Ok(AuthorizedRequest {
            meta: self.meta.clone(),
            payload,
            grant,
            policy: self.policy.clone(),
        })
    }
}

impl AuthorizedRequest<ResourceIntent> {
    /// Only the session knows whether a parsed PATCH changes ICE generation.
    /// Reuse its verified subject, policy and original expiry without credentials.
    pub fn authorize_restart(&self) -> Result<(), AuthError> {
        if self.payload.action != ResourceAction::Patch
            || self.meta.protocol != AuthProtocol::WebRtcResource
        {
            return Err(AuthError::forbidden("invalid parent action"));
        }
        let payload = ResourceIntent {
            session_id: self.payload.session_id.clone(),
            action: ResourceAction::RestartIce,
        };
        AdmissionService::evaluate(
            self.policy.as_ref(),
            &self.meta,
            payload.action(),
            Identity {
                subject: self.grant.subject.clone(),
                expires_at: self.grant.expires_at,
            },
        )?;
        Ok(())
    }
}

impl AuthorizedRequest<ResourceIntent> {
    /// Re-evaluate admission policy for a subsequent command on the same WebRTC
    /// resource without retaining raw credentials. Inherits the earliest grant expiry.
    pub fn reauthorize(
        &self,
        action: ResourceAction,
    ) -> Result<AuthorizedRequest<ResourceIntent>, AuthError> {
        if self.grant.is_expired() {
            return Err(AuthError::unauthorized("grant expired"));
        }
        let payload = ResourceIntent {
            session_id: self.payload.session_id.clone(),
            action,
        };
        let mut meta = self.meta.clone();
        meta.request_id = Uuid::now_v7();
        meta.received_at = Instant::now();
        let grant = AdmissionService::evaluate(
            self.policy.as_ref(),
            &meta,
            payload.action(),
            Identity {
                subject: self.grant.subject.clone(),
                expires_at: self.grant.expires_at,
            },
        )?;
        Ok(AuthorizedRequest {
            meta,
            payload,
            grant,
            policy: self.policy.clone(),
        })
    }
}

impl AuthorizedRequest<PlayIntent> {
    /// Re-evaluate admission policy when an authorized master/manifest request fans out to a
    /// fixed simulcast layer (preserving the verified subject, request metadata, and earliest
    /// grant expiry).
    pub fn authorize_sub_play(
        &self,
        layer: LayerSelection,
    ) -> Result<AuthorizedRequest<PlayIntent>, AuthError> {
        if !matches!(self.meta.protocol, AuthProtocol::Hls | AuthProtocol::Dash) {
            return Err(AuthError::forbidden(
                "sub-play layer expansion requires HLS or DASH",
            ));
        }
        let options = PlaybackOptions::new(
            self.payload.options.tracks(),
            self.payload.options.replay(),
            layer,
        )
        .map_err(|_| AuthError::forbidden("invalid layer"))?;
        let payload = PlayIntent {
            stream: self.payload.stream.clone(),
            options,
        };
        let grant = AdmissionService::evaluate(
            self.policy.as_ref(),
            &self.meta,
            payload.action(),
            Identity {
                subject: self.grant.subject.clone(),
                expires_at: self.grant.expires_at,
            },
        )?;
        Ok(AuthorizedRequest {
            meta: self.meta.clone(),
            payload,
            grant,
            policy: self.policy.clone(),
        })
    }
}

/// The connection owns a verified identity, never the original credential.
/// Every target (including a repeat) still gets a separate policy decision.
#[derive(Clone)]
pub struct VerifiedConnection {
    service: AdmissionService,
    meta: RequestMeta,
    identity: Identity,
}

impl VerifiedConnection {
    pub fn authorize<T: Intent>(&self, payload: T) -> Result<AuthorizedRequest<T>, AuthError> {
        if !matches!(payload.action(), Action::Publish(_) | Action::Play(_)) {
            return Err(AuthError::forbidden("invalid RTMP action"));
        }
        let mut meta = self.meta.clone();
        meta.request_id = Uuid::now_v7();
        meta.received_at = Instant::now();
        let grant = AdmissionService::evaluate(
            self.service.policy.as_ref(),
            &meta,
            payload.action(),
            self.identity.clone(),
        )?;
        Ok(AuthorizedRequest {
            meta,
            payload,
            grant,
            policy: self.service.policy.clone(),
        })
    }
}

impl AdmissionService {
    async fn identify(
        &self,
        meta: &RequestMeta,
        credential: &AuthCredential,
        rtsp: Option<RtspRequestLine<'_>>,
        action: Option<Action<'_>>,
    ) -> Result<Identity, AuthError> {
        let close = matches!(
            action,
            Some(
                Action::Management(
                    ManagementAction::StopRelay(_) | ManagementAction::DeleteRelay(_)
                ) | Action::Resource(ResourceIntent {
                    action: ResourceAction::Delete,
                    ..
                })
            )
        );
        let lane = if close { &self.close } else { &self.requests };
        let _lease = lane.try_acquire().map_err(|source| {
            AuthError::outage(AuthUnavailable::Capacity {
                close,
                source: Arc::new(source),
            })
        })?;
        let request = AuthRequest {
            meta,
            credential,
            rtsp,
            moq_object: match action {
                Some(Action::MoqObject(intent)) => Some(intent),
                _ => None,
            },
        };
        const TIMEOUT_MS: u64 = 3000;
        let identity = tokio::time::timeout(
            Duration::from_millis(TIMEOUT_MS),
            self.authenticator.authenticate(&request),
        )
        .await
        .map_err(|source| {
            AuthError::outage(AuthUnavailable::Timeout {
                timeout_ms: TIMEOUT_MS,
                source: Arc::new(source),
            })
        })??;
        if identity.subject == Subject::Anonymous && credential != &AuthCredential::None
            || identity.expires_at.is_some_and(|t| t <= Instant::now())
        {
            return Err(AuthError::unauthorized("invalid identity"));
        }
        Ok(identity)
    }
    pub async fn rtmp_connection(
        &self,
        meta: RequestMeta,
        credential: &AuthCredential,
    ) -> Result<VerifiedConnection, AuthError> {
        if meta.protocol != AuthProtocol::Rtmp || meta.moq.is_some() {
            return Err(AuthError::forbidden("not an RTMP connection"));
        }
        let identity = self.identify(&meta, credential, None, None).await?;
        Ok(VerifiedConnection {
            service: self.clone(),
            meta,
            identity,
        })
    }
}
pub async fn authorize<T: Intent>(
    auth: &AdmissionService,
    meta: RequestMeta,
    payload: T,
    credential: &AuthCredential,
) -> Result<AuthorizedRequest<T>, AuthError> {
    authorize_request(auth, meta, payload, credential, None).await
}

pub async fn authorize_rtsp<T: Intent>(
    auth: &AdmissionService,
    meta: RequestMeta,
    payload: T,
    credential: &AuthCredential,
    line: RtspRequestLine<'_>,
) -> Result<AuthorizedRequest<T>, AuthError> {
    authorize_request(auth, meta, payload, credential, Some(line)).await
}

fn exact_moq_namespace(stream: &StreamIdentifier) -> [&str; 3] {
    [MOQ_YAMS_PREFIX, stream.app(), stream.stream_name()]
}

fn validate_moq_target(meta: &RequestMeta, action: Action<'_>) -> Result<(), AuthError> {
    let valid_target = match (meta.protocol, action, meta.moq.as_ref()) {
        (AuthProtocol::MoqObjectRelay, Action::MoqObject(_), None) => true,
        (
            AuthProtocol::Moq,
            Action::MoqDiscovery(intent),
            Some(MoqTarget {
                namespace,
                operation: MoqOperation::SubscribeNamespace | MoqOperation::SubscribeTracks,
            }),
        ) => namespace.as_slice() == intent.namespace(),
        (
            AuthProtocol::Moq,
            Action::Publish(intent),
            Some(MoqTarget {
                namespace,
                operation: MoqOperation::PublishNamespace | MoqOperation::Publish { .. },
            }),
        ) => namespace.as_slice() == exact_moq_namespace(&intent.stream),
        (
            AuthProtocol::Moq,
            Action::Play(intent),
            Some(MoqTarget {
                namespace,
                operation:
                    MoqOperation::Subscribe { .. }
                    | MoqOperation::SubscribeNamespace
                    | MoqOperation::SubscribeTracks
                    | MoqOperation::Fetch { .. }
                    | MoqOperation::Fill { .. }
                    | MoqOperation::TrackStatus { .. },
            }),
        ) => namespace.as_slice() == exact_moq_namespace(&intent.stream),
        _ => false,
    };
    if !valid_target {
        return Err(AuthError::forbidden("missing or mismatched MoQ target"));
    }
    Ok(())
}

async fn authorize_request<T: Intent>(
    auth: &AdmissionService,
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
    if matches!(
        meta.protocol,
        AuthProtocol::Moq | AuthProtocol::MoqObjectRelay
    ) {
        validate_moq_target(&meta, action)?;
    } else if meta.moq.is_some() {
        return Err(AuthError::forbidden("MoQ target outside MoQ session"));
    }
    let allowed = match action {
        Action::Publish(_) => matches!(
            meta.protocol,
            AuthProtocol::Whip
                | AuthProtocol::Rtsp
                | AuthProtocol::Rtmp
                | AuthProtocol::Moq
                | AuthProtocol::CmafIngest
                | AuthProtocol::Srt
                | AuthProtocol::Rist
                | AuthProtocol::Gb28181
        ),
        Action::Play(_) => matches!(
            meta.protocol,
            AuthProtocol::Whep
                | AuthProtocol::HttpFlv
                | AuthProtocol::HttpFmp4
                | AuthProtocol::Hls
                | AuthProtocol::Dash
                | AuthProtocol::Rtsp
                | AuthProtocol::Rtmp
                | AuthProtocol::Moq
                | AuthProtocol::Srt
                | AuthProtocol::Rist
        ),
        Action::MoqDiscovery(_) => meta.protocol == AuthProtocol::Moq,
        Action::MoqObject(_) => meta.protocol == AuthProtocol::MoqObjectRelay,
        Action::PlayMulticast(_) | Action::Describe(_) => meta.protocol == AuthProtocol::Rtsp,
        Action::Management(_) => meta.protocol == AuthProtocol::Management,
        Action::DiscoverIce(_) => matches!(meta.protocol, AuthProtocol::Whip | AuthProtocol::Whep),
        Action::Resource(_) => meta.protocol == AuthProtocol::WebRtcResource,
    };
    if !allowed {
        return Err(AuthError::forbidden("action outside protocol scope"));
    }

    let identity = auth.identify(&meta, credential, rtsp, Some(action)).await?;
    let grant = AdmissionService::evaluate(auth.policy.as_ref(), &meta, action, identity)?;
    Ok(AuthorizedRequest {
        meta,
        payload,
        grant,
        policy: auth.policy.clone(),
    })
}
