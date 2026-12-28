use std::{
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Instant,
};

use iana_formats::{
    address_family::{AddressFamilyStatic, IPv4, IPv6},
    protocol_numbers::{ProtocolNumberStatic, UDP},
};
use stun_formats::{
    attributes::rfc8489::{ErrorCode, XorMappedAddress},
    header::{MessageClass, TransactionId},
};
use turn_formats::{
    attributes::rfc8656::{
        AdditionalAddressFamily, AddressErrorCode, Data, EvenPort, Lifetime,
        RequestedAddressFamily, RequestedTransport, ReservationToken, XorRelayedAddress,
    },
    error_codes::INSUFFICIENT_CAPACITY,
};

use super::*;

use server_utils::auth::{StunAuthFuture, StunAuthRequest, StunCredentialProvider, StunSecret};
#[derive(Debug)]
struct RequireIntegrity;
impl StunCredentialProvider for RequireIntegrity {
    fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async {
            Ok(server_utils::auth::StunDecision::Verify(
                StunSecret::short_term(b"test-key"),
            ))
        })
    }
}

fn session(port: u16, pool: &Reservations) -> Session {
    let tuple = FiveTuple::new_tcp(
        "127.0.0.1:3478".parse().unwrap(),
        SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
    );
    let addresses = RelayAddresses {
        ipv4: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        ipv6: SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
    };
    Session::new(
        tuple,
        Arc::new(StunAuthenticator::new(Arc::new(RequireIntegrity))),
        addresses,
        pool.clone(),
        PendingTcpConnections::default(),
        mpsc::channel(1).0,
        mpsc::channel(1).1,
    )
    .with_observability(ObservabilityHub::with_defaults())
}

fn allocate() -> MessageBuilder {
    StunMessage::request(methods::ALLOCATE, TransactionId::new_random())
        .attr(&RequestedTransport::new(UDP::PROTOCOL))
        .unwrap()
}

fn assert_installed(session: &Session, expected: &[SocketAddr]) {
    let observations = session.obs_hub.list_nodes(Some("turn_allocation"), true);
    assert_eq!(observations.len(), expected.len());
    assert_eq!(session.allocations.len(), expected.len());
    assert_eq!(session.engine.has_allocations(), !expected.is_empty());
    for addr in expected {
        let family = iana_formats::address_family::for_address(addr);
        assert!(session.engine.has_family(family));
        assert!(!session.allocations[&family].is_closed());
        assert!(
            observations
                .iter()
                .any(|n| n.snapshot["relayed_addr"] == addr.to_string())
        );
        assert!(std::net::UdpSocket::bind(addr).is_err());
    }
    if expected.is_empty() {
        assert!(session.engine.authenticated_username().is_none());
    }
}

fn response_addresses(message: &StunMessage) -> Vec<SocketAddr> {
    message
        .get_all_attrs::<XorRelayedAddress>()
        .into_iter()
        .map(|r| r.unwrap().address())
        .collect()
}

#[tokio::test]
async fn dual_stack_signs_and_installs_only_the_relays_that_bound() {
    for (v4, v6) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut s = session(5000, &Reservations::default());
        let message = allocate()
            .attr(&AdditionalAddressFamily::new(IPv6::ADDRESS_FAMILY))
            .unwrap()
            .attr(&Lifetime::new(1200))
            .unwrap()
            .attr(&stun_formats::attributes::rfc8489::Username("alice".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_integrity_key(b"test-key"))
            .unwrap();

        let AllocateDecision::Prepare(plan) = s.engine.prepare_allocate(&message).unwrap() else {
            panic!("first Allocate returned a cached response");
        };
        let mut attempts = Vec::new();
        let prepared = PendingAllocations::prepare(plan, s.addresses, &s.reservations, |addr| {
            attempts.push(addr.is_ipv4());
            if (addr.is_ipv4() && v4) || (addr.is_ipv6() && v6) {
                Relay::bind(addr)
            } else {
                Err(io::ErrorKind::AddrInUse.into())
            }
        });
        assert_eq!(attempts, [true, false]);
        assert_installed(&s, &[]);

        let signing = Signing::fingerprint().with_integrity_key(b"test-key");
        let reply = match prepared {
            Ok(pending) => s
                .commit_allocate(
                    pending,
                    StunMessage::success_response(&message),
                    signing,
                    Some("alice".into()),
                )
                .unwrap(),
            Err(e) => {
                assert!(matches!(e, TurnSessionError::BindRelay(_)));
                let source = yams_diagnostics::find_source::<io::Error>(&e).unwrap();
                assert_eq!(source.kind(), io::ErrorKind::AddrInUse);
                let report = yams_diagnostics::DiagnosticReport::capture(&e);
                assert_eq!(report.code(), "io.address_in_use");
                assert_eq!(report.frames()[0].operation(), "turn.bind_relay");
                e.into_error_response(&message, signing).unwrap()
            }
        };
        assert!(reply.check_integrity(b"test-key"));
        assert!(reply.check_fingerprint());
        assert_eq!(reply.transaction_id(), message.transaction_id());
        let addresses = response_addresses(&reply);
        assert_eq!(addresses.iter().any(SocketAddr::is_ipv4), v4);
        assert_eq!(addresses.iter().any(SocketAddr::is_ipv6), v6);
        assert_installed(&s, &addresses);
        if !v4 && !v6 {
            assert_eq!(reply.message_class(), MessageClass::ErrorResponse);
            assert_eq!(
                reply.get_attr::<ErrorCode>().unwrap().unwrap().code,
                INSUFFICIENT_CAPACITY
            );
            continue;
        }
        assert_eq!(reply.message_class(), MessageClass::SuccessResponse);
        assert_eq!(
            reply.get_attr::<Lifetime>().unwrap().unwrap().lifetime(),
            1200
        );
        assert_eq!(
            reply.get_attr::<XorMappedAddress>().unwrap().unwrap().0,
            s.engine.five_tuple().remote_addr()
        );
        assert_eq!(s.engine.authenticated_username(), Some("alice"));
        let error = reply.get_attr::<AddressErrorCode>().transpose().unwrap();
        if v4 && v6 {
            assert!(error.is_none());
        } else {
            let error = error.unwrap();
            assert_eq!(
                error.family,
                if v4 {
                    IPv6::ADDRESS_FAMILY
                } else {
                    IPv4::ADDRESS_FAMILY
                }
            );
            assert_eq!(error.code, INSUFFICIENT_CAPACITY);
        }
    }
}

fn reservation_request() -> StunMessage {
    allocate()
        .attr(&EvenPort::new(true))
        .unwrap()
        .attr(&stun_formats::attributes::rfc8489::Username("alice".into()))
        .unwrap()
        .finish(Signing::fingerprint().with_integrity_key(b"test-key"))
        .unwrap()
}

fn assert_reserved(owner: &Session, reply: &StunMessage) -> (ReservationToken, SocketAddr) {
    let token = reply.get_attr::<ReservationToken>().unwrap().unwrap();
    let mut addr = response_addresses(reply)[0];
    assert!(addr.port().is_multiple_of(2));
    assert_installed(owner, &[addr]);
    addr.set_port(addr.port().checked_add(1).unwrap());
    assert!(std::net::UdpSocket::bind(addr).is_err());
    (token, addr)
}

async fn reserve(pool: &Reservations) -> (Session, ReservationToken, SocketAddr) {
    let mut owner = session(5001, pool);
    let reply = owner
        .process_message(&reservation_request())
        .await
        .unwrap()
        .unwrap();
    let (token, addr) = assert_reserved(&owner, &reply);
    (owner, token, addr)
}

fn redeem(token: ReservationToken) -> StunMessage {
    allocate()
        .attr(&token)
        .unwrap()
        .attr(&stun_formats::attributes::rfc8489::Username("alice".into()))
        .unwrap()
        .finish(Signing::fingerprint().with_integrity_key(b"test-key"))
        .unwrap()
}

fn prepare(s: &Session, request: &StunMessage) -> TurnSessionResult<PendingAllocations> {
    let AllocateDecision::Prepare(plan) = s.engine.prepare_allocate(request)? else {
        panic!("unexpected retransmission");
    };
    PendingAllocations::prepare(plan, s.addresses, &s.reservations, Relay::bind)
}

#[tokio::test]
async fn signing_failure_and_cancellation_restore_an_exclusive_cross_tuple_lease() {
    let pool = Reservations::default();
    let (owner, token, reserved) = reserve(&pool).await;
    let mut contender = session(5002, &pool);
    let mut winner = session(5003, &pool);
    let request = redeem(token);
    assert!(prepare(&owner, &request).is_err());
    drop(owner);

    // Cancellation after checkout must restore the unexpired lease.
    let pending = prepare(&contender, &request).unwrap();
    assert!(matches!(
        prepare(&winner, &request),
        Err(TurnSessionError::InsufficientCapacity)
    ));
    drop(pending);
    assert_installed(&contender, &[]);

    // The regular attributes fit, but the integrity and fingerprint trailer does not.
    let pending = prepare(&contender, &request).unwrap();
    let large_response = StunMessage::success_response(&request)
        .attr(&Data::new(vec![0u8; 65_480]))
        .unwrap();
    let err = contender
        .commit_allocate(
            pending,
            large_response,
            Signing::fingerprint().with_integrity_key(b"test-key"),
            Some("alice".into()),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        TurnSessionError::StunFormatError(stun_formats::errors::StunMessageError::MessageTooLong)
    ));
    assert_installed(&contender, &[]);

    let reply = winner.process_message(&request).await.unwrap().unwrap();
    assert_eq!(response_addresses(&reply), [reserved]);
    assert!(!reply.has_attr::<ReservationToken>());
    assert_installed(&winner, &[reserved]);

    let replay = contender.process_message(&request).await.unwrap().unwrap();
    assert_eq!(
        replay.get_attr::<ErrorCode>().unwrap().unwrap().code,
        INSUFFICIENT_CAPACITY
    );
    assert_installed(&contender, &[]);
}

#[tokio::test]
async fn expiring_a_reservation_releases_the_socket_without_another_allocate() {
    let pool = Reservations::default();
    let mut owner = session(5001, &pool);
    let request = reservation_request();
    let AllocateDecision::Prepare(plan) = owner.engine.prepare_allocate(&request).unwrap() else {
        panic!("first Allocate returned a cached response");
    };
    let pending = crate::pending::tests::prepare_for_rebind(plan, owner.addresses, &pool).await;
    let reply = owner
        .commit_allocate(
            pending,
            StunMessage::success_response(&request),
            Signing::fingerprint().with_integrity_key(b"test-key"),
            Some("alice".into()),
        )
        .unwrap();
    assert!(reply.check_integrity(b"test-key"));
    let (token, reserved) = assert_reserved(&owner, &reply);
    pool.expire(Instant::now() + Duration::from_secs(60));
    std::net::UdpSocket::bind(reserved).unwrap();
    assert!(prepare(&session(5002, &pool), &redeem(token)).is_err());
}

#[tokio::test]
async fn rejected_attribute_combinations_never_consume_the_token() {
    let pool = Reservations::default();
    let (_owner, token, _reserved) = reserve(&pool).await;
    let mut s = session(5002, &pool);
    let dual = AdditionalAddressFamily::new(IPv6::ADDRESS_FAMILY);
    let single = RequestedAddressFamily::new(IPv4::ADDRESS_FAMILY);
    for request in [
        allocate().attr(&token).unwrap().attr(&single).unwrap(),
        allocate().attr(&token).unwrap().attr(&dual).unwrap(),
        allocate()
            .attr(&token)
            .unwrap()
            .attr(&EvenPort::new(false))
            .unwrap(),
        allocate().attr(&dual).unwrap().attr(&single).unwrap(),
        allocate()
            .attr(&dual)
            .unwrap()
            .attr(&EvenPort::new(true))
            .unwrap(),
        allocate()
            .attr(&AdditionalAddressFamily::new(IPv4::ADDRESS_FAMILY))
            .unwrap(),
    ] {
        let request = request
            .attr(&stun_formats::attributes::rfc8489::Username("alice".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_integrity_key(b"test-key"))
            .unwrap();
        let err = s.process_message(&request).await.unwrap().unwrap();
        assert_eq!(err.get_attr::<ErrorCode>().unwrap().unwrap().code, 400);
        assert_installed(&s, &[]);
    }
    assert!(prepare(&s, &redeem(token)).is_ok());
}

#[tokio::test]
async fn authenticated_retransmit_reuses_one_signed_reply_and_one_reservation() {
    use stun_formats::attributes::rfc8489::Username;

    let pool = Reservations::default();
    let mut s = session(5004, &pool);
    let sign = || Signing::fingerprint().with_integrity_key(b"test-key");
    let request = || {
        allocate()
            .attr(&EvenPort::new(true))
            .unwrap()
            .attr(&Username("alice".into()))
            .unwrap()
            .finish(sign())
            .unwrap()
    };

    let original = request();
    let reply = s.process_message(&original).await.unwrap().unwrap();
    assert!(reply.check_integrity(b"test-key"));
    assert!(reply.check_fingerprint());
    assert!(reply.has_attr::<ReservationToken>());
    let relays = response_addresses(&reply);
    let task = s.allocations[&IPv4::ADDRESS_FAMILY].clone();

    // Even the original transaction ID cannot bypass authentication.
    let unsigned = StunMessage::request(methods::ALLOCATE, *original.transaction_id())
        .attr(&RequestedTransport::new(UDP::PROTOCOL))
        .unwrap()
        .attr(&Username("alice".into()))
        .unwrap()
        .finish(Signing::default())
        .unwrap();
    let rejected = s.process_message(&unsigned).await.unwrap().unwrap();
    assert_eq!(rejected.message_class(), MessageClass::ErrorResponse);
    assert!(!rejected.has_attr::<ReservationToken>());

    let retry = s.process_message(&original).await.unwrap().unwrap();
    assert_eq!(retry.encode().unwrap(), reply.encode().unwrap());
    let conflict = s.process_message(&request()).await.unwrap().unwrap();
    assert_eq!(
        conflict.get_attr::<ErrorCode>().unwrap().unwrap().code,
        turn_formats::error_codes::ALLOCATION_MISMATCH
    );
    assert!(conflict.check_integrity(b"test-key"));
    assert_eq!(pool.len(), 1);
    assert!(task.same_channel(&s.allocations[&IPv4::ADDRESS_FAMILY]));
    assert_installed(&s, &relays);

    let release = StunMessage::request(methods::REFRESH, TransactionId::new_random())
        .attr(&Username("alice".into()))
        .unwrap()
        .attr(&Lifetime::new(0))
        .unwrap()
        .finish(sign())
        .unwrap();
    let released = s.process_message(&release).await.unwrap().unwrap();
    assert_eq!(released.message_class(), MessageClass::SuccessResponse);
    assert!(matches!(
        s.engine.prepare_allocate(&original),
        Err(TurnSessionError::AllocationMismatch { .. })
    ));
    let family = s.workers.join_next().await.unwrap().unwrap();
    s.allocations.remove(&family);
    assert!(s.engine.on_allocation_exited(family));
    assert!(matches!(
        s.engine.prepare_allocate(&original),
        Ok(AllocateDecision::Prepare(_))
    ));
}

#[tokio::test]
async fn malformed_turn_credentials_are_silent_before_allocation_or_management() {
    use stun_formats::attributes::rfc8489::Username;

    let mut s = session(9999, &Reservations::default());
    for request in [
        allocate(),
        StunMessage::request(methods::REFRESH, TransactionId::new_random()),
    ] {
        let mut raw = request
            .attr(&Username("PRIVATE_USER".into()))
            .unwrap()
            .finish(Signing::default())
            .unwrap()
            .encode()
            .unwrap();
        let at = raw.windows(12).position(|w| w == b"PRIVATE_USER").unwrap();
        raw[at] = 0xff;
        let malformed = StunMessage::decode(&raw).unwrap();
        assert!(s.process_message(&malformed).await.unwrap().is_none());
        assert_installed(&s, &[]);
    }
}

#[tokio::test]
async fn local_auth_failures_drop_only_the_request_and_allow_retry() {
    use stun_formats::attributes::rfc8489::Username;

    #[derive(Debug)]
    struct FailingAuth;
    impl StunCredentialProvider for FailingAuth {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match request.credential.username.as_deref() {
                    Some("offline") => Err(StunAuthError::Unavailable),
                    Some("oversized") => Err(StunAuthError::challenge(
                        "PRIVATE_REALM".repeat(6000),
                        "PRIVATE_NONCE",
                    )),
                    _ => Err(StunAuthError::Unauthorized),
                }
            })
        }
    }

    let mut s = session(9999, &Reservations::default());
    s.auth = Arc::new(StunAuthenticator::new(Arc::new(FailingAuth)));
    for user in ["offline", "oversized"] {
        let message = allocate()
            .attr(&Username(user.into()))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap();
        assert!(s.process_message(&message).await.unwrap().is_none());
        assert_installed(&s, &[]);
    }
    let retry = allocate().finish(Signing::fingerprint()).unwrap();
    let reply = s.process_message(&retry).await.unwrap().unwrap();
    assert_eq!(reply.get_attr::<ErrorCode>().unwrap().unwrap().code, 401);
    assert_installed(&s, &[]);

    // Seed only the engine's committed state. Failed lookups must never
    // reach a relay worker, even on a zero-lifetime refresh.
    let success = StunMessage::success_response(&retry)
        .finish(Signing::fingerprint())
        .unwrap();
    s.engine.commit_allocate(
        Some("pinned".into()),
        std::iter::once("127.0.0.1:4000".parse().unwrap()),
        &success,
    );
    for user in ["offline", "oversized"] {
        let refresh = StunMessage::request(methods::REFRESH, TransactionId::new_random())
            .attr(&Username(user.into()))
            .unwrap()
            .attr(&Lifetime::new(0))
            .unwrap()
            .finish(Signing::fingerprint())
            .unwrap();
        assert!(s.process_message(&refresh).await.unwrap().is_none());
        assert!(s.engine.has_family(IPv4::ADDRESS_FAMILY));
        assert_eq!(s.engine.authenticated_username(), Some("pinned"));
    }
}

#[tokio::test]
async fn verified_rejection_failure_preserves_the_live_allocation_and_its_owner() {
    use stun_formats::{
        attributes::rfc8489::{Nonce, Realm, Username},
        errors::StunMessageError,
    };
    use yams_diagnostics::{DiagnosticReport, find_source, testing::LogBuffer};

    #[derive(Debug)]
    struct Oversized;
    impl StunCredentialProvider for Oversized {
        fn lookup<'a>(&'a self, _: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async {
                Ok(StunDecision::Verify(StunSecret::LongTerm {
                    realm: "PRIVATE_REALM".repeat(6000),
                    nonce: "PRIVATE_NONCE".into(),
                    integrity_key: b"test-key".to_vec(),
                }))
            })
        }
    }

    let mut s = session(5010, &Reservations::default());
    let sign = || Signing::fingerprint().with_integrity_key(b"test-key");
    let allocate = allocate()
        .attr(&Username("alice".into()))
        .unwrap()
        .finish(sign())
        .unwrap();
    let reply = s.process_message(&allocate).await.unwrap().unwrap();
    let relays = response_addresses(&reply);
    assert_eq!(relays.len(), 1);
    let task = s.allocations[&IPv4::ADDRESS_FAMILY].clone();

    let release = StunMessage::request(methods::REFRESH, TransactionId::new_random())
        .attr(&Username("alice".into()))
        .unwrap()
        .attr(&Realm("PRIVATE_CLIENT".into()))
        .unwrap()
        .attr(&Nonce("PRIVATE_OLD".into()))
        .unwrap()
        .attr(&Lifetime::new(0))
        .unwrap()
        .finish(sign())
        .unwrap();
    let request = s
        .engine
        .build_auth_request(&release, StunAction::Manage)
        .unwrap();
    let Ok(StunDecision::Verify(secret)) = Oversized.lookup(&request).await else {
        panic!("expected material")
    };
    let Err(error) =
        s.engine
            .verify_authenticated_request(&release, request.credential.username, Ok(secret))
    else {
        panic!("local encoding failure was discarded")
    };
    assert!(matches!(
        error,
        TurnSessionError::Authentication(StunAuthFailure::Rejection(_))
    ));
    assert!(matches!(
        find_source::<StunMessageError>(&error),
        Some(StunMessageError::MessageTooLong)
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "stun.message_too_long");
    assert!(report.to_string().contains("status=438"));
    assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let _recorder = metrics::set_default_local_recorder(&recorder);
    let logs = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let original = s.auth.clone();
    s.auth = Arc::new(StunAuthenticator::new(Arc::new(Oversized)));
    for _ in 0..3 {
        assert!(s.process_message(&release).await.unwrap().is_none());
        assert_installed(&s, &relays);
        assert!(task.same_channel(&s.allocations[&IPv4::ADDRESS_FAMILY]));
        assert_eq!(s.engine.authenticated_username(), Some("alice"));
    }
    let counters = recorder.handle().render();
    assert!(
        counters
            .lines()
            .any(|line| line == "yams_turn_auth_rejection_failed_total 3"),
        "{counters}"
    );
    assert!(!counters.contains("yams_turn_lookup_failed_total"));
    assert!(!counters.contains("yams_turn_invalid_credentials_total"));
    assert!(!counters.contains("PRIVATE"));
    let output = logs.contents();
    let sampled: Vec<_> = output
        .lines()
        .filter(|line| line.contains("stun.message_too_long"))
        .collect();
    assert_eq!(sampled.len(), 2, "{output}");
    assert!(sampled[0].contains("count=1"));
    assert!(sampled[1].contains("count=2"));
    assert!(!output.contains("PRIVATE"));

    s.auth = original;
    let released = s.process_message(&release).await.unwrap().unwrap();
    assert_eq!(released.message_class(), MessageClass::SuccessResponse);
    assert_eq!(
        released.get_attr::<Lifetime>().unwrap().unwrap().lifetime(),
        0
    );
    assert!(released.check_integrity(b"test-key") && released.check_fingerprint());
    let family = tokio::time::timeout(Duration::from_secs(2), s.workers.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    s.allocations.remove(&family);
    assert!(s.engine.on_allocation_exited(family));
}

#[tokio::test]
async fn invalid_classes_are_silent_and_authenticated_errors_are_signed() {
    let mut s = session(9999, &Reservations::default());
    let id = TransactionId::new_random();
    let send = StunMessage::request(methods::SEND, id)
        .finish(Signing::default())
        .unwrap();
    let indication = StunMessage::indication(StunMethod::BINDING, id)
        .finish(Signing::default())
        .unwrap();
    let response = StunMessage::error_response(&send)
        .finish(Signing::default())
        .unwrap();
    for ignored in [send, indication, response] {
        assert!(s.process_message(&ignored).await.unwrap().is_none());
    }
    for method in [
        methods::CHANNEL_BIND,
        methods::CREATE_PERMISSION,
        methods::REFRESH,
    ] {
        let request = StunMessage::request(method, id)
            .attr(&stun_formats::attributes::rfc8489::Username("alice".into()))
            .unwrap()
            .finish(Signing::fingerprint().with_integrity_key(b"test-key"))
            .unwrap();
        let reply = s.process_message(&request).await.unwrap().unwrap();
        assert_eq!(reply.message_class(), MessageClass::ErrorResponse);
        assert!(reply.check_integrity(b"test-key"));
    }
}

#[tokio::test]
async fn closed_request_and_lost_reply_distinguish_the_commit_boundary() {
    let (tx, mut rx) = mpsc::channel(1);
    let call = || {
        allocation_call(&tx, "refresh", AddressFamily::IPV4, |result_tx| {
            AllocationCommand::Refresh {
                lifetime: None,
                address_family: None,
                result_tx,
            }
        })
    };
    let (result, ()) = tokio::join!(call(), async {
        drop(rx.recv().await.unwrap());
    });
    let lost = result.unwrap_err();
    assert!(matches!(lost, TurnSessionError::ReplyLost(_)));
    assert!(yams_diagnostics::find_source::<oneshot::error::RecvError>(&lost).is_some());
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&lost).frames()[0].operation(),
        "turn.reply"
    );

    drop(rx);
    let closed = call().await.unwrap_err();
    assert!(matches!(closed, TurnSessionError::CommandClosed(_)));
    assert!(yams_diagnostics::find_source::<mpsc::error::SendError<()>>(&closed).is_some());
    let report = yams_diagnostics::DiagnosticReport::capture(&closed);
    assert!(report.to_string().contains("method=refresh"));
    assert_eq!(report.frames()[0].operation(), "turn.command");
}

#[test]
fn lossy_queue_reports_pressure_without_overwriting_the_accepted_datagram() {
    let (tx, mut rx) = mpsc::channel(1);
    let mut dropped = FailureCount::default();
    let mut send = |value| try_datagram(&tx, value, &mut dropped, "turn.to_client");
    assert_eq!(send(1), Delivery::Queued);
    assert_eq!(send(2), Delivery::Dropped);
    assert_eq!(rx.try_recv().unwrap(), 1);
    drop(rx);
    assert_eq!(send(3), Delivery::Closed);
    assert_eq!(dropped.total(), 1);
}
