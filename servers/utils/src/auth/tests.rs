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
