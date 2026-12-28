use stream_types::{LayerId, LayerSelection};

use super::*;
#[derive(Debug)]
struct Policy;
impl Authenticator for Policy {
    fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            if !matches!(req.credential,AuthCredential::Bearer(t) if t=="NEVER_LOG") {
                return Err(AuthError::unauthorized("challenge"));
            }
            Ok(Identity::authenticated("issuer", "viewer"))
        })
    }
}
#[tokio::test]
async fn granted_intent_preserves_scope_and_never_keeps_credentials() {
    let auth = AdmissionService::new(Arc::new(Policy), Arc::new(Policy));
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
    impl Authenticator for Expired {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async {
                Ok(Identity {
                    expires_at: Some(Instant::now()),
                    subject: Subject::Anonymous,
                })
            })
        }
    }
    let expired = AdmissionService::new(Arc::new(Expired), std::sync::Arc::new(RequireIdentity));
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "test".into()).unwrap(),
        options: Default::default(),
    };
    for (policy, protocol) in [
        (AdmissionService::local_development(), AuthProtocol::Whip),
        (AdmissionService::local_development(), AuthProtocol::Stun),
        (expired, AuthProtocol::Whep),
    ] {
        let meta = RequestMeta::new(protocol, None, None);
        assert!(matches!(
            authorize(&policy, meta, play.clone(), &AuthCredential::None).await,
            Err(AuthError::Forbidden { .. } | AuthError::Unauthorized { .. })
        ));
    }
}

impl AccessPolicy for Policy {
    fn evaluate(&self, req: PolicyInput<'_>) -> Result<Decision, AuthError> {
        let Action::Play(play) = req.action else {
            return Err(AuthError::forbidden("action"));
        };
        if play.stream.stream_name() != "allowed" {
            return Err(AuthError::forbidden("target"));
        }

        Ok(Decision::Allow(Approval {
            attributes: PublicAttributes::new("premium".into()).unwrap(),
            ..Default::default()
        }))
    }
}
#[tokio::test]
async fn public_playback_is_exact_and_never_falls_back_on_invalid_credentials() {
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "one".into()).unwrap(),
        options: Default::default(),
    };
    let service = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let meta = RequestMeta::new(AuthProtocol::Whep, None, None);
    let allowed = authorize(&service, meta.clone(), play.clone(), &AuthCredential::None)
        .await
        .unwrap();
    assert!(!allowed.grant().subject.same_owner(&Subject::Anonymous));
    assert!(matches!(
        service.ice_disclosure(&allowed),
        Err(AuthError::Forbidden { .. })
    ));
    assert!(
        authorize(
            &service,
            meta.clone(),
            play.clone(),
            &AuthCredential::Bearer("invalid".into())
        )
        .await
        .is_err()
    );
    let other = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "other".into()).unwrap(),
        ..play
    };
    assert!(
        authorize(&service, meta, other, &AuthCredential::None)
            .await
            .is_err()
    );
}

fn moq_play_target(operation: MoqOperation) -> RequestMeta {
    let mut meta = RequestMeta::new(AuthProtocol::Moq, None, None);
    meta.moq = Some(MoqTarget {
        namespace: vec!["yams".into(), "live".into(), "allowed".into()],
        operation,
    });
    meta
}

#[test]
fn moq_object_names_preserve_opaque_fields_and_share_one_full_name_budget() {
    use MoqObjectOperation as Op;
    let namespace = |ns| MoqObjectIntent::try_new(ns, Op::PublishNamespace);
    let publish = |ns, track| MoqObjectIntent::try_new(ns, Op::Publish { track });
    let fields = vec![vec![0xff; 128]; 32];
    assert_eq!(namespace(fields.clone()).unwrap().namespace(), fields);
    assert!(publish(fields, vec![0]).is_err());
    assert!(publish(vec![], vec![0; 4096]).is_ok());
    assert!(publish(vec![vec![0]], vec![0; 4095]).is_ok());
    assert!(publish(vec![], vec![]).is_err());
    assert!(namespace(vec![]).is_ok());
    for invalid in [
        vec![vec![0]; 33],
        vec![vec![0; 4097]],
        vec![vec![1], vec![]],
        vec![b".".to_vec()],
        vec![b".session".to_vec(), vec![0]],
    ] {
        assert!(namespace(invalid).is_err());
    }
    let ns = vec![b".future".to_vec(), b"/\xff\0".to_vec(), b".".to_vec()];
    assert_eq!(namespace(ns.clone()).unwrap().namespace(), ns);
    for filter in [
        MoqLocationFilter::NextObject,
        MoqLocationFilter::RelativeStart { groups: 1 },
        MoqLocationFilter::AbsoluteGroupRange {
            start: (2, 0),
            end_group: 1,
        },
        MoqLocationFilter::AbsoluteRange {
            start: (2, 1),
            end: (2, 0),
        },
    ] {
        assert!(
            MoqObjectIntent::try_new(
                vec![],
                Op::Fetch {
                    track: vec![0],
                    filter
                }
            )
            .is_err()
        );
    }
}

#[tokio::test]
async fn moq_object_admission_is_disjoint_from_public_and_local_media_grants() {
    use MoqObjectOperation as Op;
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "allowed".into()).unwrap(),
        options: Default::default(),
    };
    let local = AdmissionService::local_development();
    let public = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let peer = Some("[::ffff:127.0.0.1]:99".parse().unwrap());
    let meta = RequestMeta::new(AuthProtocol::MoqObjectRelay, peer, None);
    let mut media = moq_play_target(MoqOperation::Subscribe {
        track: "video".into(),
        filter: MoqLocationFilter::NextObject,
    });
    media.peer_addr = peer;
    let none = &AuthCredential::None;
    let media_request = authorize(&local, media.clone(), play.clone(), none)
        .await
        .unwrap();
    assert!(
        authorize(&local, meta.clone(), play.clone(), none)
            .await
            .is_err()
    );
    let track = || b"video".to_vec();
    for operation in [
        Op::PublishNamespace,
        Op::SubscribeNamespace,
        Op::SubscribeTracks,
        Op::Publish { track: track() },
        Op::Subscribe {
            track: track(),
            filter: MoqLocationFilter::NextObject,
        },
        Op::Fetch {
            track: track(),
            filter: MoqLocationFilter::None,
        },
        Op::Fill {
            track: track(),
            filter: MoqLocationFilter::RelativeStart { groups: 1 },
        },
        Op::TrackStatus { track: track() },
    ] {
        let intent = MoqObjectIntent::try_new(
            vec![b"yams".to_vec(), b"live".to_vec(), b"allowed".to_vec()],
            operation,
        )
        .unwrap();
        let request = authorize(&local, meta.clone(), intent.clone(), none)
            .await
            .unwrap();
        let grant = request.grant();
        local.reauthorize_moq_object(&meta, &intent, grant).unwrap();
        assert!(
            authorize(&public, meta.clone(), intent.clone(), none)
                .await
                .is_err()
        );
        assert!(
            local
                .reauthorize_moq_object(&meta, &intent, media_request.grant())
                .is_err()
        );
        assert!(local.reauthorize_moq_play(&media, &play, grant).is_err());
        let mut ambiguous = meta.clone();
        ambiguous.moq = media.moq.clone();
        let mut remote = meta.clone();
        remote.peer_addr = Some("192.0.2.2:99".parse().unwrap());
        for invalid in [media.clone(), ambiguous, remote] {
            assert!(
                authorize(&local, invalid.clone(), intent.clone(), none)
                    .await
                    .is_err()
            );
            assert!(
                local
                    .reauthorize_moq_object(&invalid, &intent, grant)
                    .is_err()
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn moq_object_policy_rechecks_binary_targets_ranges_attributes_and_expiry() {
    use MoqObjectOperation as Op;
    use std::time::Duration;

    const FIELD: &[u8] = b"\xff\0/private";
    const TRACK: &[u8] = b"\xfe\0/track";
    const TOKEN: &[u8] = b"\xfd\0/token";
    let namespace = || vec![FIELD.to_vec(), vec![0]];
    let target = |operation| MoqObjectIntent::try_new(namespace(), operation).unwrap();
    let meta = RequestMeta::new(AuthProtocol::MoqObjectRelay, None, None);
    let credential = AuthCredential::Moq {
        token_type: 17,
        value: TOKEN.to_vec(),
    };
    #[derive(Debug)]
    struct Relay;
    impl Authenticator for Relay {
        fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                assert_eq!(req.meta.protocol, AuthProtocol::MoqObjectRelay);
                assert!(req.meta.moq.is_none());
                let intent = req.moq_object.unwrap();
                assert_eq!(intent.namespace(), [FIELD, &[0]]);
                assert_eq!(intent.operation(), &Op::SubscribeTracks);
                let subject = match req.credential {
                    AuthCredential::Moq {
                        token_type: 17,
                        value,
                    } if value == TOKEN => Identity::authenticated("issuer", "viewer").subject,
                    _ => Subject::Anonymous,
                };
                Ok(Identity {
                    subject,
                    expires_at: Some(Instant::now() + Duration::from_secs(10)),
                })
            })
        }
    }
    impl AccessPolicy for Relay {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            let Action::MoqObject(intent) = input.action else {
                panic!("wrong action")
            };
            assert_eq!(
                input.subject,
                &Identity::authenticated("issuer", "viewer").subject
            );
            if intent.namespace() != [FIELD, &[0]] {
                return Ok(Decision::Deny);
            }
            let (lifetime, label) = match intent.operation() {
                Op::SubscribeTracks => (20, "viewer"),
                Op::Subscribe {
                    track,
                    filter: MoqLocationFilter::NextObject,
                } if track == TRACK => (15, "viewer"),
                Op::Fill {
                    track,
                    filter: MoqLocationFilter::RelativeStart { groups: 1 },
                } if track == TRACK => (2, "viewer"),
                Op::Fill { track, .. } if track == TRACK => (2, "different"),
                _ => return Ok(Decision::Deny),
            };
            Ok(Decision::Allow(Approval {
                attributes: PublicAttributes::new(label.into()).unwrap(),
                expires_at: Some(Instant::now() + Duration::from_secs(lifetime)),
                ..Default::default()
            }))
        }
    }
    let auth = AdmissionService::new(Arc::new(Relay), Arc::new(Relay));
    let prefix = target(Op::SubscribeTracks);
    let invalid = AuthCredential::Moq {
        token_type: 18,
        value: TOKEN.to_vec(),
    };
    assert!(matches!(
        authorize(&auth, meta.clone(), prefix.clone(), &invalid).await,
        Err(AuthError::Unauthorized { .. })
    ));
    let request = authorize(&auth, meta.clone(), prefix, &credential)
        .await
        .unwrap();
    let parent = request.grant();
    let subscribe = |track, filter| Op::Subscribe { track, filter };
    let track = || TRACK.to_vec();
    let op = subscribe(track(), MoqLocationFilter::NextObject);
    let live = target(op.clone());
    let subscribed = auth.reauthorize_moq_object(&meta, &live, parent).unwrap();
    assert_eq!(subscribed, *parent);
    assert_eq!(
        subscribed.expires_at,
        Some(Instant::now() + Duration::from_secs(10))
    );
    let fill = |groups| {
        target(Op::Fill {
            track: track(),
            filter: MoqLocationFilter::RelativeStart { groups },
        })
    };
    for denied in [
        MoqObjectIntent::try_new(vec![namespace().concat()], op).unwrap(),
        target(subscribe(vec![0xfe], MoqLocationFilter::NextObject)),
        target(subscribe(track(), MoqLocationFilter::None)),
        target(Op::Fetch {
            track: track(),
            filter: MoqLocationFilter::None,
        }),
        target(Op::Publish { track: track() }),
        fill(2),
    ] {
        assert!(matches!(
            auth.reauthorize_moq_object(&meta, &denied, &subscribed),
            Err(AuthError::Forbidden { .. })
        ));
    }
    let filled = auth
        .reauthorize_moq_object(&meta, &fill(1), &subscribed)
        .unwrap();
    assert_eq!(filled.attributes, parent.attributes);
    assert_eq!(filled.subject, parent.subject);
    assert_eq!(
        filled.expires_at,
        Some(Instant::now() + Duration::from_secs(2))
    );
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        auth.reauthorize_moq_object(&meta, &live, &filled),
        Err(AuthError::Unauthorized { .. })
    ));
    let debug = format!(
        "{request:?} {:?} {:?} {credential:?}",
        live.action(),
        live.operation()
    );
    for secret in [FIELD, TRACK, TOKEN] {
        assert!(!debug.contains(&format!("{secret:?}")));
        assert!(!debug.contains(&secret.escape_ascii().to_string()));
    }
}

#[tokio::test]
async fn public_moq_playback_checks_history_separately_from_live_delivery() {
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "allowed".into()).unwrap(),
        options: Default::default(),
    };
    let access = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let track = "video".to_owned();
    let live = moq_play_target(MoqOperation::Subscribe {
        track: track.clone(),
        filter: MoqLocationFilter::NextObject,
    });
    let current = authorize(&access, live, play.clone(), &AuthCredential::None)
        .await
        .unwrap();
    let fill = |filter| {
        moq_play_target(MoqOperation::Fill {
            track: track.clone(),
            filter,
        })
    };
    let first = fill(MoqLocationFilter::RelativeStart { groups: 1 });
    let granted = access
        .reauthorize_moq_play(&first, &play, current.grant())
        .unwrap();
    assert_eq!(granted.subject, current.grant().subject);
    for filter in [
        MoqLocationFilter::RelativeStart { groups: 2 },
        MoqLocationFilter::None,
        MoqLocationFilter::AbsoluteStart { start: (0, 0) },
        MoqLocationFilter::AbsoluteRange {
            start: (3, 0),
            end: (3, 1),
        },
    ] {
        assert!(matches!(
            access.reauthorize_moq_play(&fill(filter), &play, current.grant()),
            Err(AuthError::Forbidden { .. })
        ));
    }
    let fetch = moq_play_target(MoqOperation::Fetch {
        track,
        filter: MoqLocationFilter::None,
    });
    assert!(matches!(
        authorize(&access, fetch.clone(), play.clone(), &AuthCredential::None).await,
        Err(AuthError::Forbidden { .. })
    ));
    assert!(
        access
            .reauthorize_moq_play(&fetch, &play, current.grant())
            .is_err()
    );
}

#[tokio::test]
async fn moq_discovery_requires_an_explicit_decision_for_the_exact_stream() {
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "allowed".into()).unwrap(),
        options: Default::default(),
    };
    let public = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let service = AdmissionService::new(Arc::new(Policy), Arc::new(Policy));
    for operation in [
        MoqOperation::SubscribeNamespace,
        MoqOperation::SubscribeTracks,
    ] {
        let target = moq_play_target(operation);
        assert!(
            authorize(&public, target.clone(), play.clone(), &AuthCredential::None)
                .await
                .is_err()
        );
        let authorized = authorize(
            &service,
            target.clone(),
            play.clone(),
            &AuthCredential::Bearer("NEVER_LOG".into()),
        )
        .await
        .unwrap();
        let granted = service
            .reauthorize_moq_play(&target, &play, authorized.grant())
            .unwrap();
        assert_eq!(granted.subject, authorized.grant().subject);
        assert_eq!(granted.attributes, authorized.grant().attributes);
        let mut wider = target;
        wider.moq.as_mut().unwrap().namespace.pop();
        assert!(
            service
                .reauthorize_moq_play(&wider, &play, &granted)
                .is_err()
        );
    }
}

#[test]
fn moq_discovery_prefix_checks_segment_syntax_and_the_center_byte_budget() {
    let at_limit = "é".repeat(MAX_STREAM_SEGMENT_BYTES / 2);
    let app = |name: &str| MoqDiscoveryIntent::try_new(vec!["yams".into(), name.into()]);
    assert_eq!(app(&at_limit).unwrap().app(), Some(at_limit.as_str()));
    assert!(app(&format!("{at_limit}x")).is_err());
    for invalid in ["", ".", "..", "a/b", "a\\b", "a?b", "a#b", "a\0b"] {
        assert!(app(invalid).is_err());
    }
    for ns in [
        vec!["other"],
        vec!["other", "live"],
        vec!["yams", "live", "allowed"],
    ] {
        assert!(MoqDiscoveryIntent::try_new(ns.into_iter().map(String::from).collect()).is_err());
    }
}

#[tokio::test]
async fn moq_prefix_is_local_only_by_default_and_never_a_play_or_publish_target() {
    let local = AdmissionService::local_development();
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "allowed".into()).unwrap(),
        options: Default::default(),
    };
    let public = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let publish = PublishIntent {
        stream: play.stream.clone(),
    };
    let none = &AuthCredential::None;
    for operation in [
        MoqOperation::SubscribeNamespace,
        MoqOperation::SubscribeTracks,
    ] {
        for depth in 0..=2 {
            let mut meta = moq_play_target(operation.clone());
            meta.peer_addr = Some("[::ffff:127.0.0.1]:99".parse().unwrap());
            let target = meta.moq.as_mut().unwrap();
            target.namespace.truncate(depth);
            let prefix = MoqDiscoveryIntent::try_new(target.namespace.clone()).unwrap();
            assert_eq!(prefix.app(), (depth == 2).then_some("live"));
            let request = authorize(&local, meta.clone(), prefix.clone(), none)
                .await
                .unwrap();
            let grant = request.grant();
            local
                .reauthorize_moq_discovery(&meta, &prefix, grant)
                .unwrap();
            local.authorize_moq_candidate(&meta, &play, grant).unwrap();
            assert!(
                authorize(&public, meta.clone(), prefix.clone(), none)
                    .await
                    .is_err()
            );
            assert!(
                authorize(&local, meta.clone(), play.clone(), none)
                    .await
                    .is_err()
            );
            assert!(local.reauthorize_moq_play(&meta, &play, grant).is_err());
            let mut publishing = meta.clone();
            publishing.moq.as_mut().unwrap().operation = MoqOperation::PublishNamespace;
            assert!(
                authorize(&local, publishing.clone(), publish.clone(), none)
                    .await
                    .is_err()
            );
            let mut mismatch = meta.clone();
            mismatch
                .moq
                .as_mut()
                .unwrap()
                .namespace
                .push("other".into());
            let mut other_protocol = meta.clone();
            other_protocol.protocol = AuthProtocol::Whep;
            let mut no_target = other_protocol.clone();
            no_target.moq = None;
            meta.peer_addr = Some("192.0.2.2:99".parse().unwrap());
            for wrong in [publishing, mismatch, other_protocol, no_target, meta] {
                assert!(
                    authorize(&local, wrong.clone(), prefix.clone(), none)
                        .await
                        .is_err()
                );
                assert!(
                    local
                        .reauthorize_moq_discovery(&wrong, &prefix, grant)
                        .is_err()
                );
                assert!(local.authorize_moq_candidate(&wrong, &play, grant).is_err());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn moq_prefix_candidate_subscribe_and_fill_have_independent_decisions() {
    use std::time::Duration;

    #[derive(Debug)]
    struct Tracks;
    impl AccessPolicy for Tracks {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            let target = input.meta.moq.as_ref().unwrap();
            assert_eq!(
                input.subject,
                &Identity::authenticated("issuer", "viewer").subject
            );
            let seconds = match (input.action, &target.operation) {
                (Action::MoqDiscovery(prefix), MoqOperation::SubscribeTracks)
                    if prefix.app() == Some("live") =>
                {
                    assert_eq!(target.namespace, prefix.namespace());
                    30
                }
                (Action::Play(play), MoqOperation::SubscribeTracks) => {
                    assert_eq!(
                        target.namespace,
                        ["yams", "live", play.stream.stream_name()]
                    );
                    match play.stream.stream_name() {
                        "allowed" => 10,
                        "changed" => return Ok(Decision::Allow(Approval::default())),
                        _ => return Ok(Decision::Deny),
                    }
                }
                (Action::Play(_), MoqOperation::Subscribe { track, .. }) if track == "video" => 20,
                (Action::Play(_), MoqOperation::Fill { track, .. }) if track == "video" => 2,
                _ => return Ok(Decision::Deny),
            };
            Ok(Decision::Allow(Approval {
                attributes: PublicAttributes::new("premium".into()).unwrap(),
                expires_at: Some(Instant::now() + Duration::from_secs(seconds)),
                ..Default::default()
            }))
        }
    }

    let auth = AdmissionService::new(Arc::new(Policy), Arc::new(Tracks));
    let mut meta = moq_play_target(MoqOperation::SubscribeTracks);
    let target = meta.moq.as_mut().unwrap();
    target.namespace.pop();
    let prefix = MoqDiscoveryIntent::try_new(target.namespace.clone()).unwrap();
    let credential = AuthCredential::Bearer("NEVER_LOG".into());
    let authorized = authorize(&auth, meta.clone(), prefix.clone(), &credential)
        .await
        .unwrap();
    let parent = authorized.grant();
    let mut other = meta.clone();
    other.moq.as_mut().unwrap().operation = MoqOperation::SubscribeNamespace;
    assert!(
        auth.reauthorize_moq_discovery(&other, &prefix, parent)
            .is_err()
    );
    let root = MoqDiscoveryIntent::try_new(Vec::new()).unwrap();
    other = meta.clone();
    other.moq.as_mut().unwrap().namespace.clear();
    assert!(
        auth.reauthorize_moq_discovery(&other, &root, parent)
            .is_err()
    );
    let play = |app: &str, name: &str| PlayIntent {
        stream: StreamIdentifier::new(app.into(), name.into()).unwrap(),
        options: Default::default(),
    };
    for denied in [
        play("other", "allowed"),
        play("live", "SECRET"),
        play("live", "changed"),
    ] {
        let error = auth
            .authorize_moq_candidate(&meta, &denied, parent)
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("SECRET"));
    }
    let play = play("live", "allowed");
    let candidate = auth.authorize_moq_candidate(&meta, &play, parent).unwrap();
    let live = |track: &str| {
        moq_play_target(MoqOperation::Subscribe {
            track: track.into(),
            filter: MoqLocationFilter::NextObject,
        })
    };
    assert!(
        auth.reauthorize_moq_play(&live("audio"), &play, &candidate)
            .is_err()
    );
    let subscribed = auth
        .reauthorize_moq_play(&live("video"), &play, &candidate)
        .unwrap();
    let fill = moq_play_target(MoqOperation::Fill {
        track: "video".into(),
        filter: MoqLocationFilter::RelativeStart { groups: 1 },
    });
    let filled = auth
        .reauthorize_moq_play(&fill, &play, &subscribed)
        .unwrap();
    for (grant, seconds) in [
        (parent, 30),
        (&candidate, 10),
        (&subscribed, 10),
        (&filled, 2),
    ] {
        assert_eq!(grant.subject, parent.subject);
        assert_eq!(grant.attributes.label(), Some("premium"));
        assert_eq!(
            grant.expires_at,
            Some(Instant::now() + Duration::from_secs(seconds))
        );
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(auth.reauthorize_moq_play(&fill, &play, &filled).is_err());
    let renewed = auth
        .reauthorize_moq_discovery(&meta, &prefix, parent)
        .unwrap();
    assert_eq!(&renewed, parent);
    tokio::time::advance(Duration::from_secs(28)).await;
    assert!(
        auth.reauthorize_moq_discovery(&meta, &prefix, parent)
            .is_err()
    );
    assert!(auth.authorize_moq_candidate(&meta, &play, parent).is_err());
}

#[tokio::test(start_paused = true)]
async fn moq_update_keeps_subject_and_deadline_and_rechecks_target() {
    let auth = AdmissionService::new(Arc::new(Policy), Arc::new(Policy));
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "allowed".into()).unwrap(),
        options: Default::default(),
    };
    let meta = moq_play_target(MoqOperation::Subscribe {
        track: "audio".into(),
        filter: MoqLocationFilter::NextObject,
    });
    let initial = authorize(
        &auth,
        meta.clone(),
        play.clone(),
        &AuthCredential::Bearer("NEVER_LOG".into()),
    )
    .await
    .unwrap();
    let mut parent = initial.grant().clone();
    let lifetime = std::time::Duration::from_secs(2);
    parent.expires_at = Some(Instant::now() + lifetime);
    let update = auth.reauthorize_moq_play(&meta, &play, &parent).unwrap();
    assert_eq!(update.subject, parent.subject);
    assert_eq!(update.expires_at, parent.expires_at);
    assert_eq!(update.attributes, parent.attributes);
    let mut wrong = meta.clone();
    wrong.moq.as_mut().unwrap().namespace[2] = "other".into();
    assert!(auth.reauthorize_moq_play(&wrong, &play, &parent).is_err());
    wrong = meta.clone();
    wrong.protocol = AuthProtocol::Whep;
    assert!(auth.reauthorize_moq_play(&wrong, &play, &parent).is_err());
    tokio::time::advance(lifetime).await;
    assert!(matches!(
        auth.reauthorize_moq_play(&meta, &play, &update),
        Err(AuthError::Unauthorized { .. })
    ));
}
#[test]
fn explicit_denial_wins_and_empty_rule_sets_fail() {
    let meta = RequestMeta::new(AuthProtocol::Management, None, None);
    let input = PolicyInput {
        meta: &meta,
        action: Action::Management(&ManagementAction::Overview),
        subject: &Subject::Anonymous,
    };
    assert!(Rules::all_of(vec![]).is_err());
    let rules = Rules::any_of(vec![
        Arc::new(super::admission::LocalDevelopment::default()),
        Arc::new(RequireIdentity),
    ])
    .unwrap();
    assert!(matches!(rules.evaluate(input).unwrap(), Decision::Deny));
}

#[tokio::test(start_paused = true)]
async fn backend_timeout_releases_request_capacity() {
    #[derive(Debug)]
    struct Slow;
    impl Authenticator for Slow {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(std::future::pending())
        }
    }
    let service = AdmissionService::new(Arc::new(Slow), std::sync::Arc::new(RequireIdentity));
    // Fill the reserved delete lane while the authenticator is still pending.
    // Ordinary requests keep their own permits and reach the backend.
    let pending_delete = || {
        Box::pin(authorize(
            &service,
            RequestMeta::new(AuthProtocol::WebRtcResource, None, None),
            ResourceIntent {
                session_id: "PRIVATE".into(),
                action: ResourceAction::Delete,
            },
            &AuthCredential::None,
        ))
    };
    let mut held = Vec::new();
    for _ in 0..16 {
        let mut item = pending_delete();
        assert!(
            item.as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        held.push(item);
    }
    let full = pending_delete().await.unwrap_err();
    assert!(matches!(
        yams_diagnostics::find_source::<tokio::sync::TryAcquireError>(&full),
        Some(tokio::sync::TryAcquireError::NoPermits)
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&full)
        .with_fallback(full.reason())
        .to_string();
    assert!(
        report.contains("cause=capacity") && report.contains("close=true"),
        "{report}"
    );
    assert!(!report.contains("PRIVATE"));
    for _ in 0..2 {
        let before = Instant::now();
        let result = authorize(
            &service,
            RequestMeta::new(AuthProtocol::Whep, None, None),
            PlayIntent {
                stream: StreamIdentifier::new("live".into(), "test".into()).unwrap(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await;
        let error = result.unwrap_err();
        assert!(yams_diagnostics::find_source::<tokio::time::error::Elapsed>(&error).is_some());
        assert_eq!(error.reason().code(), "auth.unavailable");
        assert_eq!(before.elapsed(), std::time::Duration::from_secs(3));
    }
}

#[tokio::test]
async fn instance_policy_partitions_cursors_and_blocks_global_aggregates() {
    #[derive(Debug)]
    struct Restricted(&'static str);
    impl AccessPolicy for Restricted {
        fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Ok(Decision::Allow(Approval {
                instance_id: Some(self.0.into()),
                ..Default::default()
            }))
        }
    }
    let meta = RequestMeta::new(AuthProtocol::Management, None, None);
    let auth = |id| AdmissionService::new(Arc::new(Policy), Arc::new(Restricted(id)));
    let credential = AuthCredential::Bearer("NEVER_LOG".into());
    let mut partitions = Vec::new();
    for id in ["old", "new"] {
        let service = auth(id);
        let request = authorize(
            &service,
            meta.clone(),
            ManagementAction::LiveEvents,
            &credential,
        )
        .await
        .unwrap();
        let scope = request.grant().access_scope();
        assert_eq!(scope.instance_id.as_deref(), Some(id));
        partitions.push(scope.partition);
        let discovery = authorize(
            &service,
            meta.clone(),
            ManagementAction::MoqEndpoint,
            &credential,
        )
        .await
        .unwrap();
        assert_eq!(
            discovery.grant().access_scope().instance_id.as_deref(),
            Some(id)
        );
        for action in [
            ManagementAction::Overview,
            ManagementAction::ServerInfo,
            ManagementAction::ReadNode,
            ManagementAction::WatchNode,
        ] {
            assert!(matches!(
                authorize(&service, meta.clone(), action, &credential).await,
                Err(AuthError::Forbidden { .. })
            ));
        }
    }
    assert_ne!(partitions[0], partitions[1]);
    let rules = Rules::all_of(vec![
        Arc::new(Restricted("old")),
        Arc::new(Restricted("new")),
    ])
    .unwrap();
    assert!(matches!(
        rules
            .evaluate(PolicyInput {
                meta: &meta,
                action: Action::Management(&ManagementAction::EventHistory),
                subject: &Subject::Anonymous
            })
            .unwrap(),
        Decision::Deny
    ));
}

#[tokio::test]
async fn local_access_requires_a_verified_loopback_peer() {
    let local = AdmissionService::local_development();
    for (peer, allowed) in [
        (None, false),
        (Some("[::ffff:127.0.0.1]:99"), true),
        (Some("192.0.2.2:99"), false),
    ] {
        let meta = RequestMeta::new(
            AuthProtocol::Management,
            peer.map(|p| p.parse().unwrap()),
            None,
        );
        for action in [
            ManagementAction::Overview,
            ManagementAction::ReadNode,
            ManagementAction::WatchNode,
        ] {
            assert_eq!(
                authorize(&local, meta.clone(), action, &AuthCredential::None)
                    .await
                    .is_ok(),
                allowed
            );
        }
    }
}

#[tokio::test]
async fn permissive_policy_cannot_turn_viewer_proofs_into_node_access() {
    #[derive(Debug)]
    struct Viewer(Subject);
    impl Authenticator for Viewer {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async {
                Ok(Identity {
                    subject: self.0.clone(),
                    expires_at: None,
                })
            })
        }
    }
    impl AccessPolicy for Viewer {
        fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Ok(Decision::Allow(Approval::default()))
        }
    }
    for subject in [Subject::Anonymous, Subject::WhepResource([0; 32])] {
        let viewer = Arc::new(Viewer(subject));
        let service = AdmissionService::new(viewer.clone(), viewer);
        for action in [ManagementAction::ReadNode, ManagementAction::WatchNode] {
            let meta = RequestMeta::new(AuthProtocol::Management, None, None);
            assert!(matches!(
                authorize(&service, meta, action, &AuthCredential::None).await,
                Err(AuthError::Forbidden { .. })
            ));
        }
    }
}

#[test]
fn missing_all_of_branch_preserves_alternatives_and_backend_failures() {
    #[derive(Debug)]
    struct Outage;
    impl AccessPolicy for Outage {
        fn evaluate(&self, _: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Err(AuthError::unavailable())
        }
    }
    let input = PolicyInput {
        meta: &RequestMeta::new(AuthProtocol::Management, None, None),
        action: Action::Management(&ManagementAction::Overview),
        subject: &Subject::Anonymous,
    };
    let miss = || Arc::new(PublicPlayback(vec![]));
    let first = Rules::all_of(vec![
        miss(),
        Arc::new(super::admission::LocalDevelopment::default()),
    ])
    .unwrap();
    let second = Rules::all_of(vec![
        Arc::new(super::admission::LocalDevelopment::default()),
    ])
    .unwrap();
    let rules = Rules::any_of(vec![Arc::new(first), Arc::new(second)]).unwrap();
    assert!(matches!(rules.evaluate(input), Ok(Decision::Allow(_))));
    let failed = Rules::all_of(vec![miss(), Arc::new(Outage)]).unwrap();
    assert!(matches!(
        failed.evaluate(input),
        Err(AuthError::Unavailable {
            source: AuthUnavailable::Provider,
            ..
        })
    ));
}

#[tokio::test]
async fn public_playback_allows_only_track_subsets_of_the_approved_stream() {
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "one".into()).unwrap(),
        options: Default::default(),
    };
    let mut audio = play.clone();
    audio.options = PlaybackOptions::new(
        stream_types::TrackSelection::AudioOnly,
        Default::default(),
        Default::default(),
    )
    .unwrap();
    let meta = RequestMeta::new(AuthProtocol::Whep, None, None);
    let full = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    assert!(
        authorize(&full, meta.clone(), audio.clone(), &AuthCredential::None)
            .await
            .is_ok()
    );
    let narrow = AdmissionService::public_playback(vec![audio]).unwrap();
    assert!(
        authorize(&narrow, meta, play, &AuthCredential::None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn public_whep_proof_never_grants_publish_management_or_restart() {
    let play = PlayIntent {
        stream: StreamIdentifier::new("live".into(), "one".into()).unwrap(),
        options: Default::default(),
    };
    let auth = AdmissionService::public_playback(vec![play.clone()]).unwrap();
    let mut request = authorize(
        &auth,
        RequestMeta::new(AuthProtocol::Whep, None, None),
        play.clone(),
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let proof = auth.bind_whep_resource(&mut request).unwrap();
    assert!(auth.bind_whep_resource(&mut request).is_none());
    assert!(!format!("{request:?}").contains(&proof));
    let bearer = AuthCredential::Bearer(proof);
    for action in [
        ResourceAction::Patch,
        ResourceAction::Delete,
        ResourceAction::SelectLayer,
        ResourceAction::ResetLayer,
    ] {
        let allowed = authorize(
            &auth,
            RequestMeta::new(AuthProtocol::WebRtcResource, None, None),
            ResourceIntent {
                session_id: "one".into(),
                action,
            },
            &bearer,
        )
        .await
        .unwrap();
        assert!(request.grant().subject.same_owner(&allowed.grant().subject));
        assert!(allowed.authorize_restart().is_err());
    }
    assert!(
        authorize(
            &auth,
            RequestMeta::new(AuthProtocol::Management, None, None),
            ManagementAction::ServerInfo,
            &bearer
        )
        .await
        .is_err()
    );
    assert!(
        authorize(
            &auth,
            RequestMeta::new(AuthProtocol::Whip, None, None),
            PublishIntent {
                stream: play.stream.clone()
            },
            &bearer
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn public_playback_allows_http_fmp4_play_and_denies_cmaf_ingest_publish() {
    let stream = StreamIdentifier::new("live".into(), "fmp4".into()).unwrap();
    let allow_public = AdmissionService::public_playback(vec![PlayIntent {
        stream: stream.clone(),
        options: Default::default(),
    }])
    .unwrap();

    let play_ok = authorize(
        &allow_public,
        RequestMeta::new(AuthProtocol::HttpFmp4, None, None),
        PlayIntent {
            stream: stream.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await;
    assert!(play_ok.is_ok());

    let hls_play_ok = authorize(
        &allow_public,
        RequestMeta::new(AuthProtocol::Hls, None, None),
        PlayIntent {
            stream: stream.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await;
    assert!(hls_play_ok.is_ok());

    let dash_play_ok = authorize(
        &allow_public,
        RequestMeta::new(AuthProtocol::Dash, None, None),
        PlayIntent {
            stream: stream.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await;
    assert!(dash_play_ok.is_ok());

    let publish_denied = authorize(
        &allow_public,
        RequestMeta::new(AuthProtocol::CmafIngest, None, None),
        PublishIntent {
            stream: stream.clone(),
        },
        &AuthCredential::None,
    )
    .await;
    assert!(matches!(publish_denied, Err(AuthError::Forbidden { .. })));

    // Auto -> Fixed sub-layer is permitted for HLS/DASH public playback, denied for WHEP.
    let hls_auto = hls_play_ok.unwrap();
    assert!(
        hls_auto
            .authorize_sub_play(LayerSelection::Fixed(LayerId::new("h".to_owned()).unwrap()))
            .is_ok()
    );
    let dash_auto = dash_play_ok.unwrap();
    assert!(
        dash_auto
            .authorize_sub_play(LayerSelection::Fixed(LayerId::new("l".to_owned()).unwrap()))
            .is_ok()
    );

    let whep_auto = authorize(
        &allow_public,
        RequestMeta::new(AuthProtocol::Whep, None, None),
        PlayIntent {
            stream: stream.clone(),
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    assert!(matches!(
        whep_auto.authorize_sub_play(LayerSelection::Fixed(LayerId::new("h".to_owned()).unwrap())),
        Err(AuthError::Forbidden { .. })
    ));

    // Custom policy restricting layer `h` still rejects unauthorized sub-layers and
    // returns a bound `AuthorizedRequest<PlayIntent>` inheriting subject + earliest expiry.
    #[derive(Debug)]
    struct OnlyLowLayer {
        parent_ttl: std::time::Duration,
        sub_ttl: std::time::Duration,
    }
    impl Authenticator for OnlyLowLayer {
        fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            let ttl = self.parent_ttl;
            Box::pin(async move {
                Ok(Identity {
                    subject: Identity::authenticated("iss", "u").subject,
                    expires_at: Some(Instant::now() + ttl),
                })
            })
        }
    }
    impl AccessPolicy for OnlyLowLayer {
        fn evaluate(&self, input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            let Action::Play(play) = input.action else {
                return Ok(Decision::Deny);
            };
            match play.options.preferred_layer() {
                None => Ok(Decision::Allow(Approval::default())),
                Some("l") => Ok(Decision::Allow(Approval {
                    expires_at: Some(Instant::now() + self.sub_ttl),
                    attributes: PublicAttributes::new("low-tier".into()).unwrap(),
                    ..Default::default()
                })),
                Some(_) => Ok(Decision::Deny),
            }
        }
    }
    let policy = Arc::new(OnlyLowLayer {
        parent_ttl: std::time::Duration::from_secs(30),
        sub_ttl: std::time::Duration::from_secs(90),
    });
    let layer_auth = AdmissionService::new(policy.clone(), policy);
    let peer: SocketAddr = "127.0.0.1:8123".parse().unwrap();
    let master_opts = PlaybackOptions::new(
        stream_types::TrackSelection::VideoOnly,
        stream_types::ReplayPolicy::from(2),
        LayerSelection::Auto,
    )
    .unwrap();
    let master_req = authorize(
        &layer_auth,
        RequestMeta::new(AuthProtocol::Hls, Some(peer), Some("sess-1".into())),
        PlayIntent {
            stream: stream.clone(),
            options: master_opts,
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let parent_expiry = master_req.grant().expires_at.unwrap();
    let sub_req = master_req
        .authorize_sub_play(LayerSelection::Fixed(LayerId::new("l".to_owned()).unwrap()))
        .unwrap();
    assert_eq!(sub_req.meta().request_id, master_req.meta().request_id);
    assert_eq!(sub_req.meta().protocol, AuthProtocol::Hls);
    assert_eq!(sub_req.meta().peer_addr, Some(peer));
    assert_eq!(sub_req.meta().session_id.as_deref(), Some("sess-1"));
    assert_eq!(sub_req.payload().stream, stream);
    assert_eq!(
        sub_req.payload().options.tracks(),
        stream_types::TrackSelection::VideoOnly
    );
    assert_eq!(
        sub_req.payload().options.replay(),
        stream_types::ReplayPolicy::from(2)
    );
    assert_eq!(sub_req.payload().options.preferred_layer(), Some("l"));
    assert_eq!(sub_req.grant().subject, master_req.grant().subject);
    assert_eq!(
        sub_req.grant().expires_at,
        Some(parent_expiry),
        "sub-play grant must inherit earliest expires_at from parent grant"
    );
    assert_eq!(sub_req.grant().attributes.label(), Some("low-tier"));
    assert!(matches!(
        master_req.authorize_sub_play(LayerSelection::Fixed(LayerId::new("h".to_owned()).unwrap())),
        Err(AuthError::Forbidden { .. })
    ));

    // Also verify tighter sub-layer policy expiry wins when sub_ttl < parent_ttl.
    let tighter_sub = Arc::new(OnlyLowLayer {
        parent_ttl: std::time::Duration::from_secs(90),
        sub_ttl: std::time::Duration::from_secs(10),
    });
    let tighter_auth = AdmissionService::new(tighter_sub.clone(), tighter_sub);
    let wider_master = authorize(
        &tighter_auth,
        RequestMeta::new(AuthProtocol::Dash, Some(peer), None),
        PlayIntent {
            stream,
            options: Default::default(),
        },
        &AuthCredential::None,
    )
    .await
    .unwrap();
    let tighter_req = wider_master
        .authorize_sub_play(LayerSelection::Fixed(LayerId::new("l".to_owned()).unwrap()))
        .unwrap();
    assert!(
        tighter_req.grant().expires_at.unwrap() < wider_master.grant().expires_at.unwrap(),
        "tighter sub-layer approval deadline must narrow grant expiry"
    );

    // Non-HLS/DASH protocols cannot expand sub-play grants even under permissive policies.
    let local_dev = AdmissionService::local_development();
    let loopback = Some("127.0.0.1:9000".parse().unwrap());
    for proto in [
        AuthProtocol::Whep,
        AuthProtocol::HttpFlv,
        AuthProtocol::HttpFmp4,
        AuthProtocol::Rtmp,
    ] {
        let req = authorize(
            &local_dev,
            RequestMeta::new(proto, loopback, None),
            PlayIntent {
                stream: StreamIdentifier::new("live".into(), "sim".into()).unwrap(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        assert!(
            matches!(
                req.authorize_sub_play(LayerSelection::Fixed(
                    LayerId::new("h".to_owned()).unwrap()
                )),
                Err(AuthError::Forbidden { .. })
            ),
            "expected authorize_sub_play to reject {proto:?}"
        );
    }
    for proto in [AuthProtocol::Hls, AuthProtocol::Dash] {
        let req = authorize(
            &local_dev,
            RequestMeta::new(proto, loopback, None),
            PlayIntent {
                stream: StreamIdentifier::new("live".into(), "sim".into()).unwrap(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap();
        assert!(
            req.authorize_sub_play(LayerSelection::Fixed(LayerId::new("h".to_owned()).unwrap()))
                .is_ok(),
            "expected authorize_sub_play to permit {proto:?}"
        );
    }
}
