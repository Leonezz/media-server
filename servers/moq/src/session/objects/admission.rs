//! Per-request admission for opaque objects. The engine has already applied
//! §8.9 token-cache operations in wire order. A resolved alias proves no access.
use std::net::SocketAddr;

use tokio_util::bytes::Bytes;

use moq_adapter::egress::SubscriptionSettings;
use moq_formats::{
    primitives::{FullTrackName, TrackNamespace},
    transport::{error_codes::RequestErrorCode, kvp::RawParamValue, params::MessageParameter},
};
use moq_proto::moqt_engine::{DiscoveryEvent, MoqtSessionEvent};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthError, AuthProtocol, AuthUnavailable, Grant,
    MoqObjectIntent, MoqObjectOperation as Operation, RequestMeta, authorize,
};
use yams_diagnostics::frame;

use crate::session::binding::{
    Rejection, RequestResult,
    admission::{credential, policy_filter},
    restrict_expiry,
};

/// The dispatcher resolves the original request ID against its live state.
/// An update can never supply a replacement track name.
pub(super) enum Parent<'a> {
    Subscription {
        track: &'a FullTrackName,
        settings: SubscriptionSettings,
        grant: &'a Grant,
    },
    Discovery {
        namespace: &'a TrackNamespace,
        tracks: bool,
        grant: &'a Grant,
    },
}

pub(super) enum Candidate<'a> {
    Namespace(&'a TrackNamespace),
    Track {
        track: &'a FullTrackName,
        settings: SubscriptionSettings,
        fill: Option<&'a [MessageParameter]>,
    },
}

enum Proof {
    Authenticate {
        credential: AuthCredential,
        previous: Option<Grant>,
    },
    Reauthorize(Grant),
}

pub(super) struct Admission {
    meta: RequestMeta,
    proof: Proof,
    selection: Selection,
}

struct Selection {
    target: MoqObjectIntent,
    fill: Option<MoqObjectIntent>,
}

fn metadata(peer_addr: SocketAddr, session_id: &str) -> RequestMeta {
    RequestMeta::new(
        AuthProtocol::MoqObjectRelay,
        Some(peer_addr),
        Some(session_id.to_owned()),
    )
}

fn denied(error: AuthError) -> Rejection {
    let (code, phrase) = match &error {
        AuthError::Unavailable {
            source: AuthUnavailable::Capacity { .. },
            ..
        } => (
            RequestErrorCode::ExcessiveLoad,
            "admission capacity exhausted",
        ),
        AuthError::Unavailable {
            source: AuthUnavailable::Timeout { .. },
            ..
        } => (RequestErrorCode::Timeout, "admission timeout"),
        AuthError::Unavailable { .. } => (RequestErrorCode::InternalError, "admission unavailable"),
        _ => (RequestErrorCode::Unauthorized, "unauthorized"),
    };
    let reason = error.reason();
    Rejection::new(code, phrase)
        .caused_by(error, frame!("moq.object.authorize").with_reason(reason))
}

fn target(namespace: &TrackNamespace, operation: Operation) -> RequestResult<MoqObjectIntent> {
    MoqObjectIntent::try_new(
        namespace.0.iter().map(|part| part.to_vec()).collect(),
        operation,
    )
    .map_err(|error| {
        let reason = error.reason();
        Rejection::new(RequestErrorCode::DoesNotExist, "invalid object target")
            .caused_by(error, frame!("moq.object.target").with_reason(reason))
    })
}

fn discovery(tracks: bool) -> Operation {
    if tracks {
        Operation::SubscribeTracks
    } else {
        Operation::SubscribeNamespace
    }
}

impl Selection {
    fn single(namespace: &TrackNamespace, operation: Operation) -> RequestResult<Self> {
        Ok(Self {
            target: target(namespace, operation)?,
            fill: None,
        })
    }

    fn subscription(
        track: &FullTrackName,
        settings: SubscriptionSettings,
        fill: Option<&[MessageParameter]>,
    ) -> RequestResult<Self> {
        let live = target(
            &track.namespace,
            Operation::Subscribe {
                track: track.name.to_vec(),
                filter: policy_filter(settings.filter)?,
            },
        )?;
        let fill = settings
            .fill(fill)
            .map(|settings| {
                target(
                    &track.namespace,
                    Operation::Fill {
                        track: track.name.to_vec(),
                        filter: policy_filter(settings.filter)?,
                    },
                )
            })
            .transpose()?;
        Ok(Self { target: live, fill })
    }
}

// A Bytes slice into a request frame could retain the token even after its
// parameter is removed. Detach every retained name and binary property.
fn detach_namespace(namespace: &mut TrackNamespace) {
    for part in &mut namespace.0 {
        *part = Bytes::copy_from_slice(part);
    }
}

fn detach_track(track: &mut FullTrackName) {
    detach_namespace(&mut track.namespace);
    track.name = Bytes::copy_from_slice(&track.name);
}

impl Admission {
    pub(super) fn prepare(
        event: &mut MoqtSessionEvent,
        peer_addr: SocketAddr,
        session_id: &str,
        parent: Option<Parent<'_>>,
    ) -> RequestResult<Self> {
        use MoqtSessionEvent as Event;
        let (parameters, selection, previous) = match (event, parent) {
            (Event::PublishNamespaceRequested { request, .. }, None) => {
                detach_namespace(&mut request.namespace);
                let selection = Selection::single(&request.namespace, Operation::PublishNamespace);
                (&mut request.parameters, selection, None)
            }
            (Event::PublishRequested { request, .. }, None) => {
                detach_track(&mut request.track);
                for property in &mut request.track_properties {
                    if let RawParamValue::Bytes(bytes) = &mut property.value {
                        *bytes = Bytes::copy_from_slice(bytes);
                    }
                }
                let selection = Selection::single(
                    &request.track.namespace,
                    Operation::Publish {
                        track: request.track.name.to_vec(),
                    },
                );
                (&mut request.parameters, selection, None)
            }
            (Event::SubscribeRequested { request, .. }, None) => {
                detach_track(&mut request.track);
                let selection = Selection::subscription(
                    &request.track,
                    SubscriptionSettings::new(request),
                    request.fill_parameters(),
                );
                (&mut request.parameters, selection, None)
            }
            (Event::FetchRequested { request, .. }, None) => {
                detach_track(&mut request.track);
                let filter = request.filter();
                let selection = if filter.is_relative() {
                    Err(Rejection::new(
                        RequestErrorCode::InvalidRange,
                        "relative standalone FETCH",
                    ))
                } else {
                    policy_filter(filter).and_then(|filter| {
                        Selection::single(
                            &request.track.namespace,
                            Operation::Fetch {
                                track: request.track.name.to_vec(),
                                filter,
                            },
                        )
                    })
                };
                (&mut request.parameters, selection, None)
            }
            (Event::TrackStatusRequested { request, .. }, None) => {
                detach_track(&mut request.track);
                let selection = Selection::single(
                    &request.track.namespace,
                    Operation::TrackStatus {
                        track: request.track.name.to_vec(),
                    },
                );
                (&mut request.parameters, selection, None)
            }
            (
                Event::Discovery(DiscoveryEvent::SubscribeNamespaceRequested { request, .. }),
                None,
            ) => {
                detach_namespace(&mut request.namespace_prefix);
                let selection =
                    Selection::single(&request.namespace_prefix, Operation::SubscribeNamespace);
                (&mut request.parameters, selection, None)
            }
            (Event::Discovery(DiscoveryEvent::SubscribeTracksRequested { request, .. }), None) => {
                detach_namespace(&mut request.namespace_prefix);
                let selection =
                    Selection::single(&request.namespace_prefix, Operation::SubscribeTracks);
                (&mut request.parameters, selection, None)
            }
            (
                Event::SubscriptionUpdated { update, .. },
                Some(Parent::Subscription {
                    track,
                    settings,
                    grant,
                }),
            ) => {
                let selection = Selection::subscription(
                    track,
                    settings.updated(update),
                    update.fill_parameters(),
                );
                (&mut update.parameters, selection, Some(grant))
            }
            (
                Event::Discovery(DiscoveryEvent::DiscoveryUpdated { update, .. }),
                Some(Parent::Discovery {
                    namespace,
                    tracks,
                    grant,
                }),
            ) => {
                let prefix = update
                    .parameters
                    .iter_mut()
                    .find_map(|param| {
                        if let MessageParameter::TrackNamespacePrefix(prefix) = param {
                            detach_namespace(prefix);
                            Some(&*prefix)
                        } else {
                            None
                        }
                    })
                    .unwrap_or(namespace);
                let selection = Selection::single(prefix, discovery(tracks));
                (&mut update.parameters, selection, Some(grant))
            }
            _ => {
                return Err(Rejection::new(
                    RequestErrorCode::DoesNotExist,
                    "missing request binding",
                ));
            }
        };

        let proof = credential(parameters);
        let count = parameters.len();
        parameters.retain(|p| !matches!(p, MessageParameter::AuthorizationToken(_)));
        // DELETE is still an explicit token operation. Only omission inherits
        // the old identity. A replacement credential must authenticate anew.
        let proof = match previous {
            Some(parent) if count == parameters.len() => Proof::Reauthorize(parent.clone()),
            _ => Proof::Authenticate {
                credential: proof?,
                previous: previous.cloned(),
            },
        };
        Ok(Self {
            meta: metadata(peer_addr, session_id),
            proof,
            selection: selection?,
        })
    }

    pub(super) async fn authorize(self, auth: &AdmissionService) -> RequestResult<Grant> {
        let Selection { target, fill } = self.selection;
        let grant = match self.proof {
            Proof::Reauthorize(parent) => auth
                .reauthorize_moq_object(&self.meta, &target, &parent)
                .map_err(denied)?,
            Proof::Authenticate {
                credential,
                previous,
            } => {
                if previous.as_ref().is_some_and(Grant::is_expired) {
                    return Err(denied(AuthError::unauthorized("expired parent")));
                }
                let (_, _, mut fresh) = authorize(auth, self.meta.clone(), target, &credential)
                    .await
                    .map_err(denied)?
                    .into_parts();
                if let Some(parent) = previous {
                    if parent.subject != fresh.subject || parent.attributes != fresh.attributes {
                        return Err(denied(AuthError::forbidden("inconsistent update grant")));
                    }
                    restrict_expiry(&mut fresh, &parent);
                    if fresh.is_expired() {
                        return Err(denied(AuthError::unauthorized("expired parent")));
                    }
                }
                fresh
            }
        };
        authorize_fill(auth, &self.meta, grant, fill)
    }
}

fn authorize_fill(
    auth: &AdmissionService,
    meta: &RequestMeta,
    grant: Grant,
    fill: Option<MoqObjectIntent>,
) -> RequestResult<Grant> {
    match fill {
        Some(fill) => auth
            .reauthorize_moq_object(meta, &fill, &grant)
            .map_err(denied),
        None => Ok(grant),
    }
}

fn authorize_prefix(
    auth: &AdmissionService,
    meta: &RequestMeta,
    prefix: &TrackNamespace,
    namespace: &TrackNamespace,
    parent: &Grant,
    operation: Operation,
) -> RequestResult<Grant> {
    if !namespace.starts_with_prefix(prefix) {
        return Err(denied(AuthError::forbidden("candidate outside prefix")));
    }
    auth.reauthorize_moq_object(meta, &target(prefix, operation)?, parent)
        .map_err(denied)
}

/// Match the announcement before exposing a requested name to its publisher.
/// Permission to announce a prefix alone never grants publication of a track.
pub(super) fn authorize_publisher(
    auth: &AdmissionService,
    peer_addr: SocketAddr,
    session_id: &str,
    prefix: &TrackNamespace,
    parent: &Grant,
    track: &FullTrackName,
) -> RequestResult<Grant> {
    let meta = metadata(peer_addr, session_id);
    let namespace = authorize_prefix(
        auth,
        &meta,
        prefix,
        &track.namespace,
        parent,
        Operation::PublishNamespace,
    )?;
    let publication = target(
        &track.namespace,
        Operation::Publish {
            track: track.name.to_vec(),
        },
    )?;
    auth.reauthorize_moq_object(&meta, &publication, &namespace)
        .map_err(denied)
}

/// Authorize disclosure at the current prefix and at the exact candidate
/// namespace. Offers also require separate live and effective fill decisions.
pub(super) fn authorize_candidate(
    auth: &AdmissionService,
    peer_addr: SocketAddr,
    session_id: &str,
    prefix: &TrackNamespace,
    parent: &Grant,
    candidate: Candidate<'_>,
) -> RequestResult<Grant> {
    let namespace = match &candidate {
        Candidate::Namespace(namespace) => *namespace,
        Candidate::Track { track, .. } => &track.namespace,
    };
    let meta = metadata(peer_addr, session_id);
    let check = |grant: &Grant, intent: MoqObjectIntent| {
        auth.reauthorize_moq_object(&meta, &intent, grant)
            .map_err(denied)
    };
    let tracks = matches!(candidate, Candidate::Track { .. });
    let mut grant = authorize_prefix(auth, &meta, prefix, namespace, parent, discovery(tracks))?;
    if namespace != prefix {
        grant = check(&grant, target(namespace, discovery(tracks))?)?;
    }
    if let Candidate::Track {
        track,
        settings,
        fill,
    } = candidate
    {
        let selection = Selection::subscription(track, settings, fill)?;
        grant = check(&grant, selection.target)?;
        grant = authorize_fill(auth, &meta, grant, selection.fill)?;
    }
    Ok(grant)
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use moq_formats::{
        primitives::{GroupId, Location, ObjectId, RequestId, TrackAlias},
        transport::{
            kvp::RawKeyValuePair,
            messages::{
                FetchRequest, PublishNamespaceRequest, PublishRequest, RequestUpdateMessage,
                SubscribeRequest, SubscribeTracksRequest,
            },
            params::{AuthToken, LocationFilter, MessageParameter as Param},
        },
    };
    use moq_quinn_proto::{Dir, Side, StreamId};
    use server_utils::auth::{
        AccessPolicy, Action, Approval, AuthFuture, AuthRequest, Authenticator, Decision, Identity,
        MoqLocationFilter, PolicyInput,
    };
    use tokio::time::Instant;

    use super::*;

    fn peer() -> SocketAddr {
        "192.0.2.7:443".parse().unwrap()
    }

    fn sid() -> StreamId {
        StreamId::new(Side::Client, Dir::Bi, 0)
    }

    fn token(value: &'static [u8]) -> Param {
        Param::AuthorizationToken(AuthToken::UseValue {
            token_type: 7,
            token_value: Bytes::from_static(value),
        })
    }

    fn name() -> FullTrackName {
        FullTrackName::new(
            TrackNamespace(vec![
                Bytes::from_static(b"\xff/"),
                Bytes::from_static(b"\0"),
            ]),
            b"\xfe\0",
        )
    }

    #[derive(Debug)]
    struct Relay;

    impl Authenticator for Relay {
        fn authenticate<'a>(&'a self, input: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                assert_eq!(input.meta.peer_addr, Some(peer()));
                assert_eq!(input.meta.session_id.as_deref(), Some("session"));
                assert!(input.meta.moq.is_none());
                assert!(input.moq_object.is_some());
                let AuthCredential::Moq {
                    token_type: 7,
                    value,
                } = input.credential
                else {
                    return Err(AuthError::unauthorized("missing proof"));
                };
                let (subject, ttl) = match value.as_slice() {
                    b"first" => ("owner", 2),
                    b"fresh" => ("owner", 30),
                    b"other" => ("different", 30),
                    b"slow" => {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        ("owner", 30)
                    }
                    _ => return Err(AuthError::unauthorized("PRIVATE")),
                };
                let mut identity = Identity::authenticated("issuer", subject);
                identity.expires_at = Some(Instant::now() + Duration::from_secs(ttl));
                Ok(identity)
            })
        }
    }

    impl AccessPolicy for Relay {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            let Action::MoqObject(intent) = input.action else {
                panic!("unexpected media action")
            };
            if intent
                .namespace()
                .last()
                .is_some_and(|field| field == b"hidden")
            {
                return Ok(Decision::Deny);
            }
            let mut approval = Approval::default();
            match intent.operation() {
                Operation::SubscribeTracks | Operation::SubscribeNamespace => {}
                Operation::Subscribe {
                    track,
                    filter: MoqLocationFilter::NextObject,
                } if track == b"\xfe\0" => {}
                Operation::Fill {
                    track,
                    filter: MoqLocationFilter::RelativeStart { groups: 1 },
                } if track == b"\xfe\0" => {
                    approval.expires_at = Some(Instant::now() + Duration::from_secs(1));
                }
                _ => return Ok(Decision::Deny),
            }
            Ok(Decision::Allow(approval))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn publisher_needs_a_current_announcement_and_an_exact_track_grant() {
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Debug, Default)]
        struct Publisher {
            withdrawn: AtomicBool,
        }
        impl AccessPolicy for Publisher {
            fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
                let Action::MoqObject(target) = input.action else {
                    return Ok(Decision::Deny);
                };
                let mut approval = Approval::default();
                match target.operation() {
                    Operation::PublishNamespace
                        if !self.withdrawn.load(Ordering::Relaxed)
                            && target.namespace() == [b"\xff/".as_slice()] => {}
                    Operation::Publish { track }
                        if target.namespace() == [b"\xff/".as_slice(), b"\0"]
                            && track == b"\xfe\0" =>
                    {
                        approval.expires_at = Some(Instant::now() + Duration::from_secs(1));
                    }
                    _ => return Ok(Decision::Deny),
                }
                Ok(Decision::Allow(approval))
            }
        }

        let policy = Arc::new(Publisher::default());
        let auth = AdmissionService::new(Arc::new(Relay), policy.clone());
        let track = name();
        let prefix = TrackNamespace(vec![track.namespace.0[0].clone()]);
        let mut event = MoqtSessionEvent::PublishNamespaceRequested {
            stream_id: sid(),
            request: PublishNamespaceRequest {
                request_id: RequestId(0),
                namespace: prefix.clone(),
                parameters: vec![token(b"first")],
            },
        };
        let parent = Admission::prepare(&mut event, peer(), "session", None)
            .unwrap()
            .authorize(&auth)
            .await
            .unwrap();
        let check = |track| authorize_publisher(&auth, peer(), "session", &prefix, &parent, track);
        let granted = check(&track).unwrap();
        assert_eq!(granted.subject, parent.subject);
        assert_eq!(
            granted.expires_at,
            Some(Instant::now() + Duration::from_secs(1))
        );
        let other = FullTrackName::new(track.namespace.clone(), b"other");
        assert_eq!(
            check(&other).unwrap_err().code,
            RequestErrorCode::Unauthorized
        );
        let outside = FullTrackName::new(
            TrackNamespace(vec![Bytes::from_static(b"\xff/extra")]),
            &track.name,
        );
        assert!(check(&outside).is_err());
        policy.withdrawn.store(true, Ordering::Relaxed);
        assert!(check(&track).is_err());
    }

    #[test]
    fn standalone_fetch_keeps_absolute_bounds_and_removes_proofs_even_on_rejection() {
        let prepare = |filter| {
            let mut event = MoqtSessionEvent::FetchRequested {
                stream_id: sid(),
                request: FetchRequest {
                    request_id: RequestId(0),
                    track: name(),
                    parameters: vec![token(b"first"), Param::LocationFilter(filter)],
                },
            };
            let result = Admission::prepare(&mut event, peer(), "session", None);
            let MoqtSessionEvent::FetchRequested { request, .. } = event else {
                unreachable!()
            };
            assert_eq!(request.parameters, [Param::LocationFilter(filter)]);
            result
        };
        let start = Location {
            group: GroupId(5),
            object: ObjectId(7),
        };
        let end = Location {
            group: GroupId(6),
            object: ObjectId(1),
        };
        let request = prepare(LocationFilter::AbsoluteRange { start, end }).unwrap();
        assert_eq!(
            request.selection.target.operation(),
            &Operation::Fetch {
                track: name().name.to_vec(),
                filter: MoqLocationFilter::AbsoluteRange {
                    start: (5, 7),
                    end: (6, 1)
                }
            },
        );
        for filter in [
            LocationFilter::NextObject,
            LocationFilter::RelativeStart { groups: 1 },
            LocationFilter::AbsoluteRange {
                start: end,
                end: start,
            },
        ] {
            assert!(matches!(
                prepare(filter),
                Err(error) if error.code == RequestErrorCode::InvalidRange
            ));
        }
    }

    #[test]
    fn retained_publish_does_not_pin_the_frame_or_its_token() {
        let frame = Bytes::copy_from_slice(b"\xff/\xfe\0propPRIVATE");
        let mut event = MoqtSessionEvent::PublishRequested {
            stream_id: sid(),
            request: PublishRequest {
                request_id: RequestId(0),
                track: FullTrackName {
                    namespace: TrackNamespace(vec![frame.slice(..2)]),
                    name: frame.slice(2..4),
                },
                track_alias: TrackAlias(9),
                parameters: vec![
                    Param::AuthorizationToken(AuthToken::Register {
                        alias: 8,
                        token_type: 7,
                        token_value: frame.slice(8..),
                    }),
                    Param::Paused(true),
                ],
                track_properties: vec![RawKeyValuePair::odd(0x61, frame.slice(4..8)).unwrap()],
            },
        };
        let admission = Admission::prepare(&mut event, peer(), "session", None).unwrap();
        assert!(frame.is_unique());
        let MoqtSessionEvent::PublishRequested { request, .. } = event else {
            unreachable!()
        };
        assert_eq!(request.parameters, [Param::Paused(true)]);
        assert_eq!(
            request.track_properties,
            [RawKeyValuePair::odd(0x61, b"prop".as_slice()).unwrap()]
        );
        assert_eq!(
            admission.selection.target.namespace(),
            [b"\xff/".as_slice()]
        );
        assert_eq!(
            admission.selection.target.operation(),
            &Operation::Publish {
                track: b"\xfe\0".to_vec()
            }
        );
        assert!(matches!(admission.proof, Proof::Authenticate {
            credential: AuthCredential::Moq { token_type: 7, value }, previous: None
        } if value == b"PRIVATE"));
    }

    #[tokio::test(start_paused = true)]
    async fn subscription_updates_distinguish_omitted_replaced_and_expired_proofs() {
        let auth = AdmissionService::new(Arc::new(Relay), Arc::new(Relay));
        let mut event = MoqtSessionEvent::SubscribeRequested {
            stream_id: sid(),
            request: SubscribeRequest {
                request_id: RequestId(0),
                track: name(),
                parameters: vec![
                    token(b"first"),
                    Param::LocationFilter(LocationFilter::NextObject),
                ],
            },
        };
        let parent = Admission::prepare(&mut event, peer(), "session", None)
            .unwrap()
            .authorize(&auth)
            .await
            .unwrap();
        let MoqtSessionEvent::SubscribeRequested { request, .. } = event else {
            unreachable!()
        };
        let prepare = |parameters| {
            let mut event = MoqtSessionEvent::SubscriptionUpdated {
                request_id: request.request_id,
                update: RequestUpdateMessage {
                    request_id: RequestId(2),
                    parameters,
                },
            };
            Admission::prepare(
                &mut event,
                peer(),
                "session",
                Some(Parent::Subscription {
                    track: &request.track,
                    settings: SubscriptionSettings::new(&request),
                    grant: &parent,
                }),
            )
        };
        for params in [vec![], vec![token(b"fresh")]] {
            assert_eq!(
                prepare(params).unwrap().authorize(&auth).await.unwrap(),
                parent
            );
        }
        for params in [
            vec![token(b"other")],
            vec![token(b"bad")],
            vec![Param::AuthorizationToken(AuthToken::Delete { alias: 1 })],
            vec![Param::LocationFilter(LocationFilter::None)],
            vec![Param::FillParameters(vec![])],
        ] {
            let error = prepare(params).unwrap().authorize(&auth).await.unwrap_err();
            assert_eq!(error.code, RequestErrorCode::Unauthorized);
            assert!(!format!("{error:?}").contains("PRIVATE"));
            assert!(yams_diagnostics::find_source::<AuthError>(&error).is_some());
        }
        let invalid = prepare(vec![token(b"first"), token(b"fresh")]);
        assert!(matches!(invalid, Err(e) if e.code == RequestErrorCode::MalformedAuthToken));
        let delayed = prepare(vec![token(b"slow")]).unwrap();
        assert_eq!(
            delayed.authorize(&auth).await.unwrap_err().code,
            RequestErrorCode::Unauthorized
        );
        assert!(parent.is_expired());
        assert!(prepare(vec![]).unwrap().authorize(&auth).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn discovery_checks_effective_prefix_each_track_and_its_fill() {
        let auth = AdmissionService::new(Arc::new(Relay), Arc::new(Relay));
        let track = name();
        let prefix = TrackNamespace(vec![track.namespace.0[0].clone()]);
        let mut event = MoqtSessionEvent::Discovery(DiscoveryEvent::SubscribeTracksRequested {
            stream_id: sid(),
            request: SubscribeTracksRequest {
                request_id: RequestId(0),
                namespace_prefix: prefix.clone(),
                parameters: vec![token(b"first")],
            },
        });
        let parent = Admission::prepare(&mut event, peer(), "session", None)
            .unwrap()
            .authorize(&auth)
            .await
            .unwrap();
        let mut hidden = prefix.clone();
        hidden.0.push(Bytes::from_static(b"hidden"));
        let mut update = MoqtSessionEvent::Discovery(DiscoveryEvent::DiscoveryUpdated {
            request_id: RequestId(0),
            update: RequestUpdateMessage {
                request_id: RequestId(2),
                parameters: vec![Param::TrackNamespacePrefix(hidden.clone())],
            },
        });
        let request = Admission::prepare(
            &mut update,
            peer(),
            "session",
            Some(Parent::Discovery {
                namespace: &prefix,
                tracks: true,
                grant: &parent,
            }),
        )
        .unwrap();
        assert!(request.authorize(&auth).await.is_err());
        let check =
            |candidate| authorize_candidate(&auth, peer(), "session", &prefix, &parent, candidate);
        assert!(check(Candidate::Namespace(&hidden)).is_err());
        let partial = TrackNamespace(vec![Bytes::from_static(b"\xff/extra")]);
        assert!(check(Candidate::Namespace(&partial)).is_err());
        let settings = SubscriptionSettings {
            filter: LocationFilter::NextObject,
            ..Default::default()
        };
        let fill = [Param::LocationFilter(LocationFilter::RelativeStart {
            groups: 1,
        })];
        let grant = check(Candidate::Track {
            track: &track,
            settings,
            fill: Some(&fill),
        })
        .unwrap();
        assert_eq!(
            grant.expires_at,
            Some(Instant::now() + Duration::from_secs(1))
        );
        let other = FullTrackName::new(track.namespace.clone(), b"other");
        assert!(
            check(Candidate::Track {
                track: &other,
                settings,
                fill: None
            })
            .is_err()
        );
        assert!(
            check(Candidate::Track {
                track: &track,
                settings,
                fill: Some(&[])
            })
            .is_err()
        );
        let paused = SubscriptionSettings {
            paused: true,
            ..settings
        };
        assert_eq!(
            check(Candidate::Track {
                track: &track,
                settings: paused,
                fill: Some(&[])
            })
            .unwrap(),
            parent
        );
    }
}
