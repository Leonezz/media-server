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
    let expired = AdmissionService::authenticated(Arc::new(Expired));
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
        Arc::new(super::admission::LocalDevelopment),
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
    let service = AdmissionService::authenticated(Arc::new(Slow));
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
        assert!(matches!(result, Err(AuthError::Unavailable)));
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
        assert!(matches!(
            authorize(
                &service,
                meta.clone(),
                ManagementAction::Overview,
                &credential
            )
            .await,
            Err(AuthError::Forbidden { .. })
        ));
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
