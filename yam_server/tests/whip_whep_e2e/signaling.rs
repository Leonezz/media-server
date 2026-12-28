//! WHIP/WHEP HTTP negotiation, authorization, and media identifiers.
use super::{
    http::{extract_header, send_http_request, send_http_request_with_headers},
    peer::{WHEP_OFFER, WHIP_OFFER},
    services,
};
use ice_formats::IceServerConfig;

pub(super) async fn negotiation() {
    let services = services::start().await;
    let http_port = services.port;

    // 1. CORS preflight
    let (status, headers, _) = send_http_request_with_headers(
        http_port,
        "OPTIONS",
        "/webrtc/v1/whip/live/e2e",
        None,
        &[
            ("Origin", "http://127.0.0.1:5173"),
            ("Access-Control-Request-Method", "POST"),
        ],
        "",
    )
    .await;
    assert_eq!(status, 204);
    assert_eq!(
        extract_header(&headers, "access-control-allow-origin").as_deref(),
        Some("http://127.0.0.1:5173")
    );

    // 2. WHIP publish
    let (status, headers, answer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/e2e",
        Some("application/sdp"),
        WHIP_OFFER,
    )
    .await;
    assert_eq!(status, 201);
    assert!(answer_sdp.contains("a=ice-lite"));
    assert!(answer_sdp.contains("a=recvonly"));
    assert!(answer_sdp.contains("a=setup:passive"));

    let location = extract_header(&headers, "location").expect("Location header present");
    assert!(location.starts_with("/webrtc/v1/resource/"));

    // A publishing offer cannot receive the WHEP answer.
    let (status, _, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/e2e",
        Some("application/sdp"),
        WHIP_OFFER,
    )
    .await;
    assert_eq!(status, 400);

    // 3. WHEP play on the published stream
    let (status, _headers, whep_answer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/e2e",
        Some("application/sdp"),
        &WHEP_OFFER,
    )
    .await;
    assert_eq!(status, 201);
    assert!(whep_answer.contains("a=sendonly"));
    assert!(whep_answer.contains("a=ssrc:"));

    let etag = extract_header(&headers, "etag").expect("ETag header present");

    // RFC 9725 §4.3.1–3. Trickle targets one generation. A restart targets
    // the resource itself and must work even across a generation change.
    assert!(etag.starts_with('"') && etag.ends_with('"') && etag.len() > 2);
    let mime = Some("application/trickle-ice-sdpfrag");
    let trickle_frag = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=candidate:1 1 udp 2130706431 127.0.0.1 54321 typ host\r\n";
    let patch = async |condition: Option<&str>, fragment: &str| {
        let header = condition.map(|value| ("If-Match", value));
        send_http_request_with_headers(
            http_port,
            "PATCH",
            &location,
            mime,
            header.as_slice(),
            fragment,
        )
        .await
    };
    assert_eq!(patch(None, trickle_frag).await.0, 428);
    let weak = format!("W/{etag}");
    for invalid in ["*", "\"*\"", "\"stale\"", &weak, etag.trim_matches('"')] {
        assert_eq!(patch(Some(invalid), trickle_frag).await.0, 412);
    }
    let check_trickle = async |current: &str| {
        let (status, headers, body) = patch(Some(current), trickle_frag).await;
        assert_eq!(status, 204);
        assert!(body.is_empty());
        assert!(extract_header(&headers, "etag").is_none());
    };
    check_trickle(&etag).await;

    // RFC 9110 §§5.2, 13.1.1. Multiple field lines have the same
    // semantics as an ordered list, including commas inside opaque tags.
    for (left, right, expected) in [
        ("\"old,generation\"", etag.as_str(), 204),
        (etag.as_str(), weak.as_str(), 204),
        ("\"old,generation\"", weak.as_str(), 412),
        ("*", etag.as_str(), 412),
    ] {
        let combined = format!("{left}, {right}");
        assert_eq!(patch(Some(&combined), trickle_frag).await.0, expected);
        let (status, _, _) = send_http_request_with_headers(
            http_port,
            "PATCH",
            &location,
            mime,
            &[("If-Match", left), ("If-Match", right)],
            trickle_frag,
        )
        .await;
        assert_eq!(status, expected);
    }

    let (status, _, _) = send_http_request(
        http_port,
        "PATCH",
        &location,
        Some("text/plain"),
        trickle_frag,
    )
    .await;
    assert_eq!(status, 415);

    let restart_frag = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=ice-ufrag:newRemUfrag\r\na=ice-pwd:newRemPassword123456789012\r\n";
    assert_eq!(patch(None, restart_frag).await.0, 428);
    for invalid in ["\"*\"", "\"stale\"", &weak] {
        assert_eq!(patch(Some(invalid), restart_frag).await.0, 412);
    }
    // Failed PATCHes must leave the original generation usable.
    check_trickle(&etag).await;
    let (status, restart_headers, restart_body) = patch(Some("*"), restart_frag).await;
    assert_eq!(status, 200);
    assert!(restart_body.contains("a=ice-ufrag:"));
    assert!(
        restart_headers
            .to_ascii_lowercase()
            .contains("content-type: application/trickle-ice-sdpfrag")
    );
    assert!(restart_body.lines().any(|line| line == "a=ice-lite"));
    assert!(restart_body.lines().any(|line| line == "a=mid:0"));
    let rotated = extract_header(&restart_headers, "etag").unwrap();
    assert!(rotated.starts_with('"') && rotated.ends_with('"') && rotated.len() > 2);
    assert!(rotated != etag);
    assert_eq!(patch(Some(&etag), trickle_frag).await.0, 412);
    check_trickle(&rotated).await;

    // 5. DELETE removes session, second DELETE returns 404
    let (status, _, _) = send_http_request(http_port, "DELETE", &location, None, "").await;
    assert_eq!(status, 200);

    let (status, _, _) = send_http_request(http_port, "DELETE", &location, None, "").await;
    assert_eq!(status, 404);
    services.tasks.shutdown().await;
}

#[derive(Debug)]
struct StaticBearerAuth {
    expected_token: String,
    forbidden_token: String,
}

impl server_utils::auth::Authenticator for StaticBearerAuth {
    fn authenticate<'a>(
        &'a self,
        request: &'a server_utils::auth::AuthRequest,
    ) -> server_utils::auth::AuthFuture<'a> {
        let decision = match request.credential {
            server_utils::auth::AuthCredential::Bearer(tok) if tok == &self.expected_token => {
                Ok(server_utils::auth::Identity::authenticated("test", "owner"))
            }
            server_utils::auth::AuthCredential::Bearer(tok) if tok == &self.forbidden_token => Err(
                server_utils::auth::AuthError::forbidden("insufficient scope"),
            ),
            _ => Err(server_utils::auth::AuthError::unauthorized(
                "missing or invalid bearer token",
            )),
        };
        Box::pin(async move { decision })
    }
}

pub(super) async fn authorization() {
    use std::sync::Arc;

    let auth = Arc::new(StaticBearerAuth {
        expected_token: "secret-ok".to_string(),
        forbidden_token: "secret-readonly".to_string(),
    });
    let services = services::start_authorized(
        observability::ObservabilityHub::noop(),
        services::config(),
        server_utils::auth::AdmissionService::new(
            auth,
            std::sync::Arc::new(server_utils::auth::RequireIdentity),
        ),
        |http| {
            http.with_client_ice_servers(vec![IceServerConfig::stun("stun:stun.example.net:3478")])
        },
    )
    .await;
    let http_port = services.port;

    // A browser preflight cannot discover relay credentials.
    let (code, head, _) = send_http_request_with_headers(
        http_port,
        "OPTIONS",
        "/webrtc/v1/whip/live/p1",
        None,
        &[
            ("Origin", "https://example.org"),
            ("Access-Control-Request-Method", "POST"),
        ],
        "",
    )
    .await;
    assert_eq!(code, 204);
    assert!(!head.to_ascii_lowercase().contains("link: <stun"));
    let (code, _, _) = send_http_request_with_headers(
        http_port,
        "OPTIONS",
        "/webrtc/v1/whip/live/p1",
        None,
        &[],
        "",
    )
    .await;
    assert_eq!(code, 401);
    let (code, head, _) = send_http_request_with_headers(
        http_port,
        "OPTIONS",
        "/webrtc/v1/whip/live/p1",
        None,
        &[("Authorization", "Bearer secret-ok")],
        "",
    )
    .await;
    assert_eq!(code, 204);
    assert!(
        head.to_ascii_lowercase()
            .contains("link: <stun:stun.example.net:3478>")
    );

    // 2. Missing Bearer token -> 401 Unauthorized + WWW-Authenticate: Bearer
    let (code, head, _) = send_http_request_with_headers(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        &[],
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 401);
    assert!(
        head.to_ascii_lowercase()
            .contains("www-authenticate: bearer")
    );

    // 3. Forbidden token -> 403 Forbidden
    let (code, _, _) = send_http_request_with_headers(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        &[("Authorization", "Bearer secret-readonly")],
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 403);

    // 4. Valid Bearer token -> 201 Created + Link header
    let (code, head, _) = send_http_request_with_headers(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        &[("Authorization", "Bearer secret-ok")],
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    assert!(
        head.to_ascii_lowercase()
            .contains("link: <stun:stun.example.net:3478>; rel=\"ice-server\"")
    );

    // 5. Duplicate WHIP publish to same app/stream -> 409 Conflict
    let (code, _, _) = send_http_request_with_headers(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/p1",
        Some("application/sdp"),
        &[("Authorization", "Bearer secret-ok")],
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 409);

    // 6. WHEP play -> 201 Created + a=msid in Answer SDP
    let (code, _, whep_body) = send_http_request_with_headers(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/p1",
        Some("application/sdp"),
        &[("Authorization", "Bearer secret-ok")],
        &WHEP_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    assert!(whep_body.contains("a=msid:"));
    services.tasks.shutdown().await;
}

pub(super) async fn msid() {
    let services = services::start().await;
    let http_port = services.port;

    // 1. WHIP publish with multi-stream video `a=msid` + no-stream (`"-"`) audio `a=msid`
    let whip_msid_offer = "\
v=0\r\n\
o=- 100 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0 1\r\n\
a=msid-semantic: WMS obs-main obs-backup\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96 97\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:pubMsidUf\r\n\
a=ice-pwd:pubMsidPassword1234567890\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:97 rtx/90000\r\n\
a=fmtp:97 apt=96\r\n\
a=ssrc-group:FID 101010 202020\r\n\
a=ssrc:101010 cname:obs-pub\r\n\
a=ssrc:202020 cname:obs-pub\r\n\
a=msid:obs-main cam-hd\r\n\
a=msid:obs-backup cam-hd\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:pubMsidUf\r\n\
a=ice-pwd:pubMsidPassword1234567890\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:1\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=fmtp:111 minptime=10;useinbandfec=1\r\n\
a=msid:- mic-solo\r\n";

    let (code, whip_head, whip_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/msid_demo",
        Some("application/sdp"),
        whip_msid_offer,
    )
    .await;
    assert_eq!(code, 201);
    // RFC 8830 §3.2: recvonly WHIP Answer must not emit media-level `a=msid`
    assert!(whip_ans.contains("a=msid-semantic: WMS\r\n"));
    assert!(!whip_ans.contains("a=msid:"));
    let whip_loc = extract_header(&whip_head, "location").unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap();

    // 2. Client-Offer WHEP subscriber inherits publisher's exact `a=msid` bindings via StreamCenter
    let whep_client_offer = whip_msid_offer
        .replace("a=sendonly", "a=recvonly")
        .replace("a=msid:obs-main cam-hd\r\n", "")
        .replace("a=msid:obs-backup cam-hd\r\n", "")
        .replace("a=msid:- mic-solo\r\n", "");
    let (code, whep_head, whep_ans) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/msid_demo",
        Some("application/sdp"),
        &whep_client_offer,
    )
    .await;
    assert_eq!(code, 201);
    assert!(whep_ans.contains("a=msid-semantic: WMS obs-main obs-backup\r\n"));
    assert!(whep_ans.contains("a=msid:obs-main cam-hd\r\n"));
    assert!(whep_ans.contains("a=msid:obs-backup cam-hd\r\n"));
    assert!(whep_ans.contains("a=msid:- mic-solo\r\n"));

    // Verify primary video SSRC carries `a=ssrc:<v_ssrc> msid:obs-main cam-hd` while RTX SSRC does NOT!
    let fid_line = whep_ans
        .lines()
        .find(|l| l.starts_with("a=ssrc-group:FID "))
        .unwrap();
    let mut fid_parts = fid_line["a=ssrc-group:FID ".len()..].split_whitespace();
    let whep_v_ssrc: u32 = fid_parts.next().unwrap().parse().unwrap();
    let whep_rtx_ssrc: u32 = fid_parts.next().unwrap().parse().unwrap();
    assert!(
        whep_ans.contains(&format!("a=ssrc:{whep_v_ssrc} msid:obs-main cam-hd\r\n")),
        "primary video SSRC must carry legacy-compatible RFC 5576 msid"
    );
    assert!(
        !whep_ans.contains(&format!("a=ssrc:{whep_rtx_ssrc} msid:")),
        "RTX SSRC must never carry msid"
    );
    let whep_loc = extract_header(&whep_head, "location").unwrap();
    let whep_id = whep_loc.rsplit('/').next().unwrap();

    // 3. Empty-POST Server-Offer WHEP subscriber also inherits upstream `a=msid` bindings
    let (code, _, srv_offer_sdp) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/msid_demo",
        None,
        "",
    )
    .await;
    assert_eq!(code, 201);
    assert!(srv_offer_sdp.contains("a=msid-semantic: WMS obs-main obs-backup\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:obs-main cam-hd\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:obs-backup cam-hd\r\n"));
    assert!(srv_offer_sdp.contains("a=msid:- mic-solo\r\n"));

    // 4. Verify observability snapshots on both WHIP & WHEP sessions
    for sess_id in [whip_id, whep_id] {
        let (code, _, snap_body) = send_http_request(
            http_port,
            "GET",
            &format!("/rest/v1/sessions/{sess_id}"),
            None,
            "",
        )
        .await;
        assert_eq!(code, 200);
        let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
        assert_eq!(
            snap["snapshot"]["signaling"]["msid_semantic"],
            "WMS obs-main obs-backup"
        );
        assert_eq!(
            snap["snapshot"]["signaling"]["video_msid"],
            "obs-main cam-hd, obs-backup cam-hd"
        );
        assert_eq!(snap["snapshot"]["signaling"]["audio_msid"], "- mic-solo");
    }

    // 5. Fallback when publisher has no `a=msid` -> sanitized `<app>-<stream_name>` stream ID
    let (code, _, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/plain_cam",
        Some("application/sdp"),
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let (code, _, fallback_offer) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/plain_cam",
        None,
        "",
    )
    .await;
    assert_eq!(code, 201);
    assert!(fallback_offer.contains("a=msid-semantic: WMS live-plain_cam\r\n"));
    assert!(fallback_offer.contains("a=msid:live-plain_cam video-0\r\n"));
    assert!(fallback_offer.contains("a=msid:live-plain_cam audio-1\r\n"));
    services.tasks.shutdown().await;
}

#[tokio::test]
async fn public_whep_control_is_bound_to_the_issued_resource_and_ends_with_it() {
    use server_utils::auth::{AdmissionService, PlayIntent};
    use stream_center::{events::PublishRequest, stream_source::PublishProtocol};
    let stream = stream_types::StreamIdentifier::new("live".into(), "public".into()).unwrap();
    let auth = AdmissionService::public_playback(vec![PlayIntent {
        stream: stream.clone(),
        options: Default::default(),
    }])
    .unwrap();
    let services = services::start_authorized(
        observability::ObservabilityHub::noop(),
        services::config(),
        auth,
        |http| http,
    )
    .await;
    let mut source = PublishRequest::new(PublishProtocol::WebRTC, stream);
    source.track_ids.announced_audio_codec = Some(codec_common::audio::AudioCodecCommon::OPUS);
    source.track_ids.announced_video_codec = Some(codec_common::video::VideoCodecCommon::AVC);
    source.track_ids.complete = true;
    let publication = services.center.publish(source).await.unwrap();
    let port = services.port;
    let open = |offer: &'static str| async move {
        let (status, head, sdp) = send_http_request(
            port,
            "POST",
            "/webrtc/v1/whep/live/public",
            Some("application/sdp"),
            offer,
        )
        .await;
        assert_eq!(status, 201);
        let location = extract_header(&head, "location").unwrap();
        let token = extract_header(&head, "whep-resource-token").unwrap();
        assert!(
            extract_header(&head, "access-control-expose-headers")
                .unwrap()
                .to_ascii_lowercase()
                .contains("whep-resource-token")
        );
        assert!(!location.contains(&token));
        assert!(
            extract_header(&head, "cache-control")
                .unwrap()
                .contains("no-store")
        );
        (
            location,
            format!("Bearer {token}"),
            extract_header(&head, "etag").unwrap(),
            sdp,
        )
    };
    let (first, proof, etag, _) = open(&WHEP_OFFER).await;
    let (second, other, version, offer) = open("").await;
    assert_ne!(first, second);
    assert!(proof != other);
    answer_public_whep(port, &second, &other, &version, &offer).await;
    let mime = Some("application/trickle-ice-sdpfrag");
    let fragment = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=candidate:1 1 udp 2130706431 127.0.0.1 54321 typ host\r\n";
    let headers = [("Authorization", proof.as_str())];
    for (token, expected) in [
        (other.as_str(), 403),
        ("Bearer bad", 401),
        (proof.as_str(), 204),
    ] {
        assert_eq!(
            send_http_request_with_headers(
                port,
                "PATCH",
                &first,
                mime,
                &[("Authorization", token), ("If-Match", &etag)],
                fragment
            )
            .await
            .0,
            expected
        );
    }
    let restart = "m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=mid:0\r\na=ice-ufrag:newRemUfrag\r\na=ice-pwd:newRemPassword123456789012\r\n";
    assert_eq!(
        send_http_request_with_headers(
            port,
            "PATCH",
            &first,
            mime,
            &[headers[0], ("If-Match", "*")],
            restart
        )
        .await
        .0,
        403
    );
    assert_eq!(
        send_http_request(port, "DELETE", &first, None, "").await.0,
        403
    );
    assert_eq!(
        send_http_request_with_headers(port, "DELETE", &second, None, &headers, "")
            .await
            .0,
        403
    );
    assert_eq!(
        send_http_request_with_headers(port, "DELETE", &first, None, &headers, "")
            .await
            .0,
        200
    );
    assert_eq!(
        send_http_request_with_headers(port, "DELETE", &first, None, &headers, "")
            .await
            .0,
        404
    );
    assert_eq!(
        send_http_request_with_headers(
            port,
            "DELETE",
            &second,
            None,
            &[("Authorization", &other)],
            ""
        )
        .await
        .0,
        200
    );
    publication.close().await.unwrap();
    services.tasks.shutdown().await;
}

async fn answer_public_whep(port: u16, path: &str, proof: &str, etag: &str, offer: &str) {
    use webrtc_server::{
        cert::WebRtcCertificate,
        negotiate::{WhepClientAnswerParams, negotiate_whep_server_offer_as_client},
    };
    let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
        server_offer_sdp: offer,
        local_ufrag: "playerUfrag",
        local_pwd: "playerPassword123456789012",
        cert_fingerprint: &WebRtcCertificate::generate().unwrap().sha256_fingerprint,
        local_candidates: &[],
        want_audio: true,
        want_video: true,
    })
    .unwrap();
    let (status, _, _) = send_http_request_with_headers(
        port,
        "PATCH",
        path,
        Some("application/sdp"),
        &[("Authorization", proof), ("If-Match", etag)],
        &answer.local_sdp,
    )
    .await;
    assert_eq!(status, 204);
}
