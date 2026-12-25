//! One checked protocol choice determines the transport, the tap and the
//! type of the byte stream. The supervisor owns stop, cancellation and EOF.
use super::*;
use analyzer_inputs::protocols;
use moq_client::{client::MoqCertVerification, url::MoqTargetUrl};
use rtsp_client::url::RtspTargetUrl;
use std::pin::Pin;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig};
use webrtc_proto::{transport::detect_default_candidate_ips, types::IceServerConfig};

type CaptureTask = Pin<Box<dyn Future<Output = Result<(), CaptureFailure>> + Send>>;

// Bind the validated endpoint to its driver before a feed or task exists.
// The supervisor supplies only the resources owned by this capture.
type PreparedPull = Box<dyn FnOnce(Pull) -> CaptureTask>;

fn bind<T: 'static, F>(target: T, run: fn(T, Pull) -> F) -> PreparedPull
where
    F: Future<Output = Result<(), CaptureFailure>> + Send + 'static,
{
    Box::new(move |pull| Box::pin(run(target, pull)))
}

#[derive(Clone, Copy)]
pub(super) struct Driver {
    pub protocol: LiveProtocol,
    pub prepare: fn(String, Url) -> LiveCaptureResult<PreparedPull>,
}
pub(super) struct Pull {
    pub strip: bool,
    pub moq_verification: MoqCertVerification,
    pub ice_servers: Vec<IceServerConfig>,
    pub feed: Arc<Feed>,
    pub control_rx: mpsc::Receiver<ClientControl>,
}
/// A protocol identity must select exactly one implementation, even when
/// two different schemes happen to reach the same client.
fn checked(drivers: &[Driver]) -> Result<&[Driver], analyzer_core::Key> {
    for (i, driver) in drivers.iter().enumerate() {
        if drivers[..i]
            .iter()
            .any(|d| d.protocol.id == driver.protocol.id)
        {
            return Err(driver.protocol.id);
        }
    }
    Ok(drivers)
}

pub(super) fn installed() -> &'static [Driver] {
    checked(DRIVERS).expect("built-in capture protocol IDs must be unique")
}

const DRIVERS: &[Driver] = &[
    Driver {
        protocol: protocols::HTTP_FLV,
        prepare: |_, url| Ok(bind(url, http_flv)),
    },
    Driver {
        protocol: protocols::HTTP_FMP4,
        prepare: |_, url| Ok(bind(url, http_fmp4)),
    },
    Driver {
        protocol: protocols::HTTP_TS,
        prepare: |_, url| Ok(bind(url, http_ts)),
    },
    Driver {
        protocol: protocols::HLS,
        prepare: |_, url| Ok(bind(url, hls)),
    },
    Driver {
        protocol: protocols::DASH,
        prepare: |_, url| Ok(bind(url, dash)),
    },
    Driver {
        protocol: protocols::WHEP,
        prepare: |raw, _| Ok(bind(raw, whep)),
    },
    Driver {
        protocol: protocols::RTMP,
        prepare: |raw, _| Ok(bind(raw, rtmp)),
    },
    Driver {
        protocol: protocols::RTSP,
        prepare: |raw, _| {
            let target = RtspTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, rtsp))
        },
    },
    Driver {
        protocol: protocols::MOQ,
        prepare: |raw, _| {
            let target = MoqTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, moq))
        },
    },
    Driver {
        protocol: protocols::SRT,
        prepare: |raw, _| {
            let target = srt_proto::SrtTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, srt))
        },
    },
    Driver {
        protocol: protocols::RIST,
        prepare: |raw, _| {
            let target = rist_proto::RistTargetUrl::parse(&raw).at(LiveCaptureError::InvalidUrl)?;
            Ok(bind(target, rist))
        },
    },
];

async fn http_flv(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);

    let client = HttpFlvClient::<NativeHttp1Backend>::new(HttpFlvClientConfig {
        session,
        ..Default::default()
    });
    let result = if strip {
        client
            .with_tap(FlvTagsOnly(tap))
            .pull(&parsed_url, &mut sink, control)
            .await
    } else {
        client
            .with_tap(tap)
            .pull(&parsed_url, &mut sink, control)
            .await
    };
    capture_result(result, CaptureFailure::HttpFlv, strip)
}

async fn http_fmp4(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        HttpFmp4Client::<NativeHttp1Backend>::new(HttpFmp4ClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::HttpFmp4,
        strip,
    )
}

async fn http_ts(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        mpegts_client::HttpTsClient::<NativeHttp1Backend>::new(mpegts_client::HttpTsClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::HttpTs,
        strip,
    )
}

async fn hls(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::Hls,
        strip,
    )
}

async fn dash(parsed_url: Url, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(IsobmffHttpTap::new(tap, strip))
        .pull(&parsed_url, &mut sink, control)
        .await,
        CaptureFailure::Dash,
        strip,
    )
}

async fn rtmp(url: String, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        RtmpClient::new(RtmpClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull(&url, &mut sink, control)
        .await,
        CaptureFailure::Rtmp,
        strip,
    )
}

async fn rtsp(target: RtspTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        RtspClient::new(RtspClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, &mut sink, control)
        .await,
        CaptureFailure::Rtsp,
        strip,
    )
}

/// Check the complete list before allocating the capture or opening a socket.
/// A malformed rotation pin must never be silently dropped.
pub(super) fn moq_verification(
    protocol: LiveProtocol,
    hashes: Vec<String>,
) -> LiveCaptureResult<MoqCertVerification> {
    if hashes.is_empty() {
        return Ok(MoqCertVerification::SystemRoots);
    }
    if !supports_certificate_pins(protocol) {
        return Err(LiveCaptureError::CertificatePinsUnsupported);
    }
    for (i, hash) in hashes.iter().enumerate() {
        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(LiveCaptureError::InvalidCertificatePin { index: i + 1 });
        }
    }
    Ok(MoqCertVerification::PinnedSha256Hex(hashes))
}

/// Validate all caller-supplied ICE servers upfront before spawning a capture worker.
pub(super) fn ice_servers(
    protocol: LiveProtocol,
    raw: Vec<String>,
) -> LiveCaptureResult<Vec<IceServerConfig>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if protocol != protocols::WHEP {
        return Err(LiveCaptureError::IceServersUnsupported);
    }
    let mut parsed = Vec::with_capacity(raw.len());
    for (i, entry) in raw.iter().enumerate() {
        let cfg = IceServerConfig::parse_entry(entry)
            .ctx(LiveCaptureError::InvalidIceServer, |e| {
                frame!("capture.ice_server", index = i + 1).with_reason(e.diagnostic())
            })?;
        parsed.push(cfg);
    }
    Ok(parsed)
}

/// Redact sensitive HTTP headers, query parameters, and ICE passwords at the tap boundary
/// before events enter the capture inbox, snapshots, logs, or exports.
struct WhepCaptureTap<W>(W);

fn redact_http_head(raw: &[u8]) -> Bytes {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len());
    for (line_idx, segment) in text.split_inclusive('\n').enumerate() {
        let (body, ending) = if let Some(s) = segment.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = segment.strip_suffix('\n') {
            (s, "\n")
        } else {
            (segment, "")
        };
        if line_idx == 0 {
            let mut parts = body.splitn(3, ' ');
            match (parts.next(), parts.next(), parts.next()) {
                (Some(method), Some(target), Some(version))
                    if matches!(
                        method,
                        "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "HEAD"
                    ) =>
                {
                    let redacted_target = match target.split_once('?') {
                        Some((path, _)) => format!("{path}?REDACTED"),
                        None => target.to_owned(),
                    };
                    out.push_str(method);
                    out.push(' ');
                    out.push_str(&redacted_target);
                    out.push(' ');
                    out.push_str(version);
                }
                _ => out.push_str(body),
            }
        } else if let Some((name, val)) = body.split_once(':') {
            let trimmed_name = name.trim();
            if trimmed_name.eq_ignore_ascii_case("authorization")
                || trimmed_name.eq_ignore_ascii_case("proxy-authorization")
            {
                out.push_str(name);
                out.push_str(": ");
                let scheme = val.trim_start().split_once(' ').map(|(s, _)| s);
                match scheme {
                    Some(s)
                        if s.eq_ignore_ascii_case("bearer")
                            || s.eq_ignore_ascii_case("basic")
                            || s.eq_ignore_ascii_case("digest") =>
                    {
                        out.push_str(s);
                        out.push_str(" REDACTED");
                    }
                    _ => out.push_str("REDACTED"),
                }
            } else if trimmed_name.eq_ignore_ascii_case("cookie")
                || trimmed_name.eq_ignore_ascii_case("set-cookie")
                || trimmed_name.eq_ignore_ascii_case("whep-resource-token")
                || trimmed_name.eq_ignore_ascii_case("www-authenticate")
                || trimmed_name.eq_ignore_ascii_case("proxy-authenticate")
            {
                out.push_str(name);
                out.push_str(": REDACTED");
            } else if trimmed_name.eq_ignore_ascii_case("location") {
                out.push_str(name);
                out.push_str(": ");
                let trimmed_val = val.trim_start();
                match trimmed_val.split_once('?') {
                    Some((path, _)) => {
                        out.push_str(path);
                        out.push_str("?REDACTED");
                    }
                    None => out.push_str(trimmed_val),
                }
            } else if trimmed_name.eq_ignore_ascii_case("link") {
                out.push_str(name);
                out.push(':');
                out.push_str(&redact_link_header(val));
            } else {
                out.push_str(body);
            }
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    Bytes::from(out)
}

/// Redact query strings on non-ICE URIs, non-allowlisted query params on `stun(s):`/`turn(s):`
/// URIs, and `credential` parameters inside RFC 8288 / RFC 9725 `Link` header values.
fn redact_link_uri(uri: &str) -> String {
    let Some((base, query_and_frag)) = uri.split_once('?') else {
        return uri.to_owned();
    };
    let (query, frag) = match query_and_frag.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (query_and_frag, None),
    };
    let lower_base = base.to_ascii_lowercase();
    let is_ice_scheme = lower_base.starts_with("stun:")
        || lower_base.starts_with("stuns:")
        || lower_base.starts_with("turn:")
        || lower_base.starts_with("turns:");
    let redacted_query = if is_ice_scheme {
        let mut kept = Vec::new();
        let mut redacted_any = false;
        for part in query.split('&') {
            if part.eq_ignore_ascii_case("transport=udp")
                || part.eq_ignore_ascii_case("transport=tcp")
                || part.eq_ignore_ascii_case("transport=tls")
            {
                kept.push(part);
            } else if !part.is_empty() {
                redacted_any = true;
            }
        }
        if redacted_any {
            kept.push("REDACTED");
        }
        if kept.is_empty() {
            "REDACTED".to_owned()
        } else {
            kept.join("&")
        }
    } else {
        "REDACTED".to_owned()
    };
    match frag {
        Some(f) if !f.is_empty() => format!("{base}?{redacted_query}#REDACTED"),
        Some(_) => format!("{base}?{redacted_query}#"),
        None => format!("{base}?{redacted_query}"),
    }
}

fn redact_link_header(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut rest = val;
    let mut in_quotes = false;
    let mut escaped = false;

    while let Some(ch) = rest.chars().next() {
        if in_quotes {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch == '<' {
            out.push('<');
            rest = &rest[1..];
            if let Some(end_idx) = rest.find('>') {
                out.push_str(&redact_link_uri(&rest[..end_idx]));
                out.push('>');
                rest = &rest[end_idx + 1..];
            } else {
                out.push_str(&redact_link_uri(rest));
                break;
            }
            continue;
        }
        out.push(ch);
        rest = &rest[ch.len_utf8()..];
        match ch {
            '"' => in_quotes = true,
            ';' => {
                let ws_len = rest
                    .find(|c: char| !c.is_ascii_whitespace())
                    .unwrap_or(rest.len());
                out.push_str(&rest[..ws_len]);
                rest = &rest[ws_len..];

                let key_len = rest.find(['=', ';', ',']).unwrap_or(rest.len());
                let key = &rest[..key_len];
                out.push_str(key);
                rest = &rest[key_len..];

                if key.trim().eq_ignore_ascii_case("credential") && rest.starts_with('=') {
                    out.push('=');
                    rest = &rest[1..];
                    let val_ws_len = rest
                        .find(|c: char| !c.is_ascii_whitespace())
                        .unwrap_or(rest.len());
                    out.push_str(&rest[..val_ws_len]);
                    rest = &rest[val_ws_len..];
                    out.push_str("\"REDACTED\"");

                    if let Some(after_quote) = rest.strip_prefix('"') {
                        let mut skip = 0;
                        let mut esc = false;
                        for c in after_quote.chars() {
                            skip += c.len_utf8();
                            if esc {
                                esc = false;
                            } else if c == '\\' {
                                esc = true;
                            } else if c == '"' {
                                break;
                            }
                        }
                        rest = &after_quote[skip..];
                    } else {
                        let end = rest.find([';', ',']).unwrap_or(rest.len());
                        rest = &rest[end..];
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn redact_sdp_ice_pwd(sdp: &str) -> Arc<str> {
    let mut out = String::with_capacity(sdp.len());
    for segment in sdp.split_inclusive('\n') {
        let (body, ending) = if let Some(s) = segment.strip_suffix("\r\n") {
            (s, "\r\n")
        } else if let Some(s) = segment.strip_suffix('\n') {
            (s, "\n")
        } else {
            (segment, "")
        };
        if body.trim_start().starts_with("a=ice-pwd:") {
            out.push_str("a=ice-pwd:REDACTEDICEPASSWORD00000");
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    Arc::from(out)
}

impl<W: WireTap> WireTap for WhepCaptureTap<W> {
    const ENABLED: bool = W::ENABLED;

    fn wants_keylog(&self) -> bool {
        self.0.wants_keylog()
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        let sanitized = match event {
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction,
                status_code,
                raw_head,
            }) => TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction,
                status_code,
                raw_head: redact_http_head(&raw_head),
            }),
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind,
                direction,
                sdp_text,
            }) => TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind,
                direction,
                sdp_text: redact_sdp_ice_pwd(&sdp_text),
            }),
            other => other,
        };
        self.0.on_event(now, sanitized);
    }
}

async fn whep(url: String, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        ice_servers,
        feed,
        control_rx,
        ..
    } = pull;
    let mut candidate_ips = vec![std::net::IpAddr::from([127, 0, 0, 1])];
    for ip in detect_default_candidate_ips() {
        if !candidate_ips.contains(&ip) {
            candidate_ips.push(ip);
        }
    }
    let bind_address = if candidate_ips.len() > 1 {
        std::net::IpAddr::from([0; 4])
    } else {
        std::net::IpAddr::from([127, 0, 0, 1])
    };
    let mut sink = CaptureWriter(feed.clone());
    let tap = WhepCaptureTap(CaptureWriter(feed));
    let client = WebRtcClient::<NativeHttp1Backend>::with_backend(WebRtcClientConfig {
        session: SessionOptions::ordered(),
        bind_address,
        candidate_ips,
        ice_servers,
        preflight_options: true,
        ..Default::default()
    })
    .with_tap(tap);
    capture_result(
        client
            .pull_into_sink(&url, &mut sink, Some(control_rx))
            .await,
        CaptureFailure::Whep,
        strip,
    )
}

async fn moq(target: MoqTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        control_rx,
        moq_verification,
        ..
    } = pull;
    let sink = CaptureWriter(feed.clone());
    let tap = CaptureWriter(feed);
    let session = SessionOptions::ordered();
    capture_result(
        MoqClient::new(MoqClientConfig {
            session,
            cert_verification: moq_verification,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, sink, Some(control_rx))
        .await,
        CaptureFailure::Moq,
        strip,
    )
}

async fn srt(target: srt_proto::SrtTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = MpegTsOnlyTap {
        inner: CaptureWriter(feed),
        strip,
    };
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        srt_client::SrtClient::new(srt_client::SrtClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, &mut sink, control)
        .await,
        CaptureFailure::Srt,
        strip,
    )
}

async fn rist(target: rist_proto::RistTargetUrl, pull: Pull) -> Result<(), CaptureFailure> {
    let Pull {
        strip,
        feed,
        mut control_rx,
        ..
    } = pull;
    let mut sink = CaptureWriter(feed.clone());
    let tap = MpegTsOnlyTap {
        inner: CaptureWriter(feed),
        strip,
    };
    let session = SessionOptions::ordered();
    let control = Some(&mut control_rx);
    capture_result(
        rist_client::RistClient::new(rist_client::RistClientConfig {
            session,
            ..Default::default()
        })
        .with_tap(tap)
        .pull_target(target, &mut sink, control)
        .await,
        CaptureFailure::Rist,
        strip,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn moq_verification_requires_each_pin_and_defaults_to_system_roots() {
        assert!(matches!(
            moq_verification(protocols::MOQ, vec![]).unwrap(),
            MoqCertVerification::SystemRoots
        ));
        let hashes = vec!["aB".repeat(32), "F4".repeat(32)];
        assert!(matches!(
            moq_verification(protocols::MOQ, hashes.clone()).unwrap(),
            MoqCertVerification::PinnedSha256Hex(h) if h == hashes
        ));
        assert!(matches!(
            moq_verification(protocols::HLS, hashes.clone()),
            Err(LiveCaptureError::CertificatePinsUnsupported)
        ));
        for invalid in [
            String::new(),
            "0".repeat(63),
            "0".repeat(65),
            "g".repeat(64),
        ] {
            assert!(matches!(
                moq_verification(protocols::MOQ, vec![hashes[0].clone(), invalid]),
                Err(LiveCaptureError::InvalidCertificatePin { index: 2 })
            ));
        }
    }

    #[test]
    fn installation_rejects_duplicate_ids_but_allows_shared_schemes() {
        assert!(checked(&[]).unwrap().is_empty());
        assert_eq!(checked(&DRIVERS[..2]).unwrap().len(), 2);
        let one = DRIVERS[0];
        let alias = Driver {
            protocol: LiveProtocol {
                schemes: &["variant"],
                ..one.protocol
            },
            ..one
        };
        assert_eq!(checked(&[one, alias]).err(), Some(one.protocol.id));
    }

    #[test]
    fn whep_tap_redacts_headers_and_forwards_rtx_rtcp_and_sdpfrag() {
        use analyzer_inputs::{EntityAnchor, inspect_lineage_node};
        use client_utils::tap::{RtpWireTransport, TapDir};

        let raw_head = concat!(
            "HTTP/1.1 201 Created\r\n",
            "Location: /whep/res/abc?secret=LOC_SECRET_1\r\n",
            "Link: <turn:turn.example.com:3478?transport=udp&foo=TURN_QUERY_SECRET>; rel=\"ice-server\"; username=\"alice\"; credential=\"LINK_SECRET_QUOTED\", ",
            "<turns:turn2.example.com:5349?transport=tls>; rel=\"ice-server\"; Credential=LINK_SECRET_BARE; ttl=60, ",
            "<https://ext.example.com/hook?token=EXT_QUERY_SECRET#FRAG_SECRET>; rel=\"urn:ietf:params:whep:ext:core:layer\"\r\n",
            "WHEP-Resource-Token: PROOF_SECRET_XYZ\r\n",
            "Authorization: Bearer BEARER_SECRET_XYZ\r\n",
            "Proxy-Authorization: Basic PROXY_AUTH_SECRET\r\n",
            "WWW-Authenticate: Bearer realm=\"WWW_REALM_SECRET\"\r\n",
            "Proxy-Authenticate: Digest realm=\"PROXY_REALM_SECRET\"\r\n",
            "\r\n",
        );
        let redacted = redact_http_head(raw_head.as_bytes());
        let redacted_str = std::str::from_utf8(&redacted).unwrap();
        for secret in [
            "LOC_SECRET_1",
            "TURN_QUERY_SECRET",
            "EXT_QUERY_SECRET",
            "FRAG_SECRET",
            "LINK_SECRET_QUOTED",
            "LINK_SECRET_BARE",
            "PROOF_SECRET_XYZ",
            "BEARER_SECRET_XYZ",
            "PROXY_AUTH_SECRET",
            "WWW_REALM_SECRET",
            "PROXY_REALM_SECRET",
        ] {
            assert!(!redacted_str.contains(secret), "{redacted_str}");
        }
        assert!(redacted_str.contains("Location: /whep/res/abc?REDACTED\r\n"));
        assert!(redacted_str.contains("turn:turn.example.com:3478?transport=udp&REDACTED"));
        assert!(redacted_str.contains("turns:turn2.example.com:5349?transport=tls"));
        assert!(redacted_str.contains("https://ext.example.com/hook?REDACTED#REDACTED"));
        assert!(redacted_str.contains("credential=\"REDACTED\""));
        assert!(redacted_str.contains("Credential=\"REDACTED\"; ttl=60"));
        assert!(redacted_str.contains("Proxy-Authorization: Basic REDACTED\r\n"));
        assert!(redacted_str.contains("WWW-Authenticate: REDACTED\r\n"));
        assert!(redacted_str.contains("Proxy-Authenticate: REDACTED\r\n"));
        assert!(
            !redact_sdp_ice_pwd("  a=ice-pwd:WHITESPACE_PWD_SECRET\r\n")
                .contains("WHITESPACE_PWD_SECRET")
        );

        let feed = Arc::new(Feed::new(
            protocols::WHEP.input_format(),
            CaptureLimits::default(),
            0,
        ));
        let mut tap = WhepCaptureTap(CaptureWriter(feed.clone()));
        let now = Instant::now();
        tap.on_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(201),
                raw_head: Bytes::from_static(raw_head.as_bytes()),
            }),
        );
        tap.on_event(
            now,
            TapEvent::Qos(TapQosEvent::RtxRecovered {
                media_ssrc: 0x0102_0304,
                rtx_seq: 99,
                recovered_seq: 42,
            }),
        );
        // Reduced-size compound RTCP: Receiver Report + PLI.
        let rtcp_bytes = Bytes::from_static(&[
            0x80, 0xC9, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, // RR
            0x81, 0xCE, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, // PLI
        ]);
        tap.on_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(1),
                direction: TapDir::Rx,
                kind: TapTransportKind::Rtcp {
                    transport: RtpWireTransport::Udp {
                        local: "127.0.0.1:5000".parse().unwrap(),
                        remote: "127.0.0.1:5001".parse().unwrap(),
                    },
                },
                payload: rtcp_bytes,
            },
        );
        let sdpfrag = concat!(
            "a=ice-ufrag:abcd\r\n",
            "a=ice-pwd:SECRET_FRAG_ICE_PASSWORD_123456\r\n",
            "a=mid:0\r\n",
            "a=candidate:1 1 UDP 2122252543 127.0.0.1 5000 typ host\r\n",
        );
        tap.on_event(
            now,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: "trickle-ice-sdpfrag",
                direction: TapDir::Tx,
                sdp_text: Arc::from(sdpfrag),
            }),
        );

        let mut acc = LiveSessionAccumulator::new("whep-unit", protocols::WHEP.input_format());
        let pending = std::mem::take(&mut feed.inbox.lock().unwrap().pending);
        for item in pending {
            item.apply(&mut acc, Some(now));
        }
        let session = acc.snapshot().unwrap();
        assert!(
            session
                .transport
                .iter()
                .any(|t| t.protocol == "RTX" && t.summary.contains("seq=42")),
            "expected RTX transport event; got {:?}",
            session.transport
        );
        assert!(
            session
                .packets
                .iter()
                .any(|p| p.protocol == "RTCP" && p.summary.starts_with("RTCP Rx [RR+PLI]")),
            "expected RTCP Rx [RR+PLI]; got {:?}",
            session.packets
        );
        let frag_sig = session
            .signaling
            .iter()
            .find(|s| s.protocol == "ICE-FRAG")
            .expect("expected ICE-FRAG signaling event");
        let stack = session.resolve_lineage(EntityAnchor::Signaling(frag_sig.id));
        let view = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert!(view.error_message.is_none(), "{:?}", view.error_message);
        let raw_frag = std::str::from_utf8(&view.raw_bytes).unwrap();
        assert!(!raw_frag.contains("SECRET_FRAG_ICE_PASSWORD_123456"));
        assert!(raw_frag.contains("REDACTEDICEPASSWORD00000"));
    }
}
