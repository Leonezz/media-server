use super::*;

const PROFILES: [RistProfile; 2] = [RistProfile::Simple, RistProfile::Main];
const NONCE: [u8; 8] = [0xa5; 8];
const TIMEOUT: Duration = Duration::from_secs(2);

fn peers(profile: RistProfile, start: Instant) -> (RistSessionEngine, RistSessionEngine) {
    let make = |ssrc| RistSessionEngine::new(RistSessionConfig::new(profile, ssrc), 1, start);
    (make(0x1020_3040), make(0x1122_3344))
}

fn control(profile: RistProfile, action: &RistAction) -> Bytes {
    match (profile, action) {
        (RistProfile::Simple, RistAction::SendRtcp(bytes))
        | (RistProfile::Main, RistAction::SendGre(bytes)) => bytes.clone(),
        _ => panic!("expected exactly one control datagram"),
    }
}

fn send(pending: &mut PendingEcho<'_>, now: Instant) -> Bytes {
    let packet = control(
        pending.engine.profile(),
        pending.pending_challenge(now).unwrap(),
    );
    pending.on_attempt_finished(now);
    assert!(pending.pending_challenge(now).is_none());
    packet
}

fn reply(client: &mut RistSessionEngine, request: Bytes, now: Instant) -> Bytes {
    let actions = match client.profile() {
        RistProfile::Simple => client.on_rtcp_datagram(request, now),
        RistProfile::Main => client.on_gre_datagram(request, now),
    }
    .unwrap();
    assert_eq!(actions.len(), 1);
    control(client.profile(), &actions[0])
}

#[test]
fn lost_request_or_response_recovers_once_on_a_real_client_heartbeat() {
    let t0 = Instant::now();
    for profile in PROFILES {
        for lose_response in [false, true] {
            let (mut server, mut client) = peers(profile, t0);
            let mut pending = server.begin_echo_confirmation(NONCE, t0 + TIMEOUT).unwrap();
            let first = send(&mut pending, t0);
            if lose_response {
                let _lost = reply(&mut client, first.clone(), t0);
            }
            let t1 = t0 + MAX_RTCP_INTERVAL;
            let heartbeat = client.poll(t1).unwrap();
            assert_eq!(heartbeat.len(), 1);
            // A clock tick alone never resends an unconfirmed request.
            assert!(pending.pending_challenge(t1).is_none());
            assert_eq!(
                pending.on_datagram(control(profile, &heartbeat[0]), t1, t1),
                EchoProgress::Waiting
            );
            assert_eq!(pending.engine.last_recv_at, t0);
            let retried = send(&mut pending, t1);
            assert_eq!(retried, first);
            let response = reply(&mut client, retried, t1);
            assert_eq!(
                pending.on_datagram(response.clone(), t1, t1),
                EchoProgress::Confirmed
            );
            assert_eq!(
                pending.on_datagram(response, t1, t1),
                EchoProgress::Rejected
            );
            assert!(pending.pending_challenge(t1).is_none());
            assert_eq!(pending.engine.last_recv_at, t1);
        }
    }
}

#[test]
fn retry_requires_a_fresh_plain_heartbeat_and_is_bounded_even_after_send_failure() {
    let t0 = Instant::now();
    for profile in PROFILES {
        let (mut server, mut client) = peers(profile, t0);
        let mut pending = server.begin_echo_confirmation(NONCE, t0 + TIMEOUT).unwrap();
        let heartbeat = control(profile, &client.build_heartbeat_rtcp_action().unwrap());
        let request = send(&mut pending, t0);
        let t1 = t0 + ECHO_RETRY_INTERVAL;
        let wrong = control(profile, &client.build_echo_challenge([0; 8]).unwrap());
        let foreign_response = reply(&mut client, wrong, t1);
        for bytes in [
            request.clone(),
            foreign_response,
            heartbeat.slice(..heartbeat.len() - 1),
        ] {
            assert_eq!(pending.on_datagram(bytes, t1, t1), EchoProgress::Rejected);
            assert!(pending.pending_challenge(t1).is_none());
        }
        // A report arriving before the cooldown elapsed stays ineligible even
        // when the driver polls the queue after the cooldown.
        let early = t1 - Duration::from_nanos(1);
        assert_eq!(
            pending.on_datagram(heartbeat.clone(), early, t1),
            EchoProgress::Waiting
        );
        assert!(pending.pending_challenge(t1).is_none());
        let mut now = t1;
        for _ in 0..MAX_ECHO_RETRIES {
            assert_eq!(
                pending.on_datagram(heartbeat.clone(), now, now),
                EchoProgress::Waiting
            );
            // Count each attempted send, even if the socket returned an error.
            now += Duration::from_millis(5);
            assert_eq!(send(&mut pending, now), request);
            now += ECHO_RETRY_INTERVAL;
        }
        assert_eq!(
            pending.on_datagram(heartbeat, now, now),
            EchoProgress::Waiting
        );
        assert!(pending.pending_challenge(now).is_none());
        assert_eq!(pending.engine.last_recv_at, t0);
        // Exhausting retry credit does not discard the still-valid response.
        let response = reply(&mut client, request, now);
        assert_eq!(
            pending.on_datagram(response, now, now),
            EchoProgress::Confirmed
        );
    }
}

#[test]
fn cancellation_discards_scheduled_retry_and_deadline_wins_over_queued_response() {
    let t0 = Instant::now();
    let deadline = t0 + TIMEOUT;
    for profile in PROFILES {
        let (mut server, mut client) = peers(profile, t0);
        let t1 = t0 + MAX_RTCP_INTERVAL;
        let heartbeat = control(profile, &client.build_heartbeat_rtcp_action().unwrap());
        let late = {
            let mut aborted = server.begin_echo_confirmation(NONCE, deadline).unwrap();
            let old = send(&mut aborted, t0);
            assert_eq!(
                aborted.on_datagram(heartbeat.clone(), t1, t1),
                EchoProgress::Waiting
            );
            assert!(aborted.pending_challenge(t1).is_some());
            reply(&mut client, old, t1)
        };

        let mut pending = server.begin_echo_confirmation([0x33; 8], deadline).unwrap();
        let request = send(&mut pending, t1);
        assert_eq!(pending.on_datagram(late, t1, t1), EchoProgress::Rejected);
        let last = deadline - Duration::from_nanos(1);
        assert_eq!(
            pending.on_datagram(heartbeat, last, last),
            EchoProgress::Waiting
        );
        assert!(pending.pending_challenge(last).is_some());
        assert!(pending.pending_challenge(deadline).is_none());
        let _ = send(&mut pending, last);
        let valid = reply(&mut client, request, last);
        assert_eq!(
            pending.on_datagram(valid, last, deadline),
            EchoProgress::Expired
        );
        assert_eq!(pending.engine.last_recv_at, t0);
        assert!(pending.pending_challenge(deadline).is_none());
    }
}
