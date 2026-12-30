//! Comprehensive end-to-end transport security tests for Issue #393:
//! - RTMPS push & pull with Root CA verification and untrusted-CA rejection
//! - RTSPS + SDES SRTP (`RTP/SAVPF`) TCP/UDP, plain-UDP `461` rejection, and Tap redaction
//! - HTTPS (HTTP/1.1 & HTTP/2) + HTTP/3 (`quinn-proto`) live media delivery
//! - STUNS / TURNS (TLS-TCP & DTLS-UDP) + RFC 6062 TURN-TCP relay (`403`, `446`, `CONNECTION-ATTEMPT`)
//! - WebRTC Full-ICE `RelayOnly` WHIP/WHEP over `turns:` (`?transport=tcp` & `?transport=udp`)

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use base64::Engine as _;
use client_utils::{
    http::{
        HttpClientBackend, HttpClientConfig, HttpClientConnection, HttpEndpoint, HttpMethod,
        HttpRequest, hyper_backend::HyperHttpBackend, native::NativeHttp1Backend,
    },
    sink::frame_channel,
    tap::{MemoryTap, NoopTap, TapEvent, TapSignalingEvent},
    tls::{ClientTlsConfig, RustlsClientStream},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use hls_client::client::{HlsClient, HlsClientConfig};
use http_server::{
    config::{ProtocolEndpointInfo, ServerProtocolsInfo},
    h3::PreparedHttp3Server,
    server::HttpServer,
};
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use iana_formats::protocol_numbers::{ProtocolNumberStatic, TCP};
use ice_formats::{IceMode, IceServerConfig};
use moq_formats::webtransport::{H3Frame, qpack::HeaderField};
use p256::{
    ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer as _},
    pkcs8::EncodePrivateKey as _,
};
use quinn_proto::{
    ClientConfig as QuinnClientConfig, Dir, Endpoint, EndpointConfig, Event, StreamEvent, StreamId,
    crypto::rustls::QuicClientConfig,
};
use rand::RngCore as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, PublicKeyData, SanType, SignatureAlgorithm,
    SigningKey as RcgenSigningKey,
};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtmp_server::server::RtmpServer;
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::{RtspClientEngineConfig, RtspSrtpPolicy, RtspTransportPreference},
};
use rtsp_server::server::RtspServer;
use rustls::{RootCertStore, pki_types::CertificateDer};
use server_utils::{
    auth::{
        AdmissionService, OpenBinding, StunAuthError, StunAuthFuture, StunAuthRequest,
        StunCredential, StunCredentialProvider, StunDecision, StunSecret,
    },
    tls::{CertificateSource, ServerTlsAcceptor, ServerTlsConfig, ValidatedCertBundle},
};
use stream_center::{gop::MediaFrame, stream_center::StreamCenter};
use stun_client_core::client::StunClient;
use stun_server::server::STUNServer;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::mpsc,
    time::timeout,
};
use tokio_util::bytes::{Bytes, BytesMut};
use tokio_util::sync::CancellationToken;
use turn_client::{
    config::{TurnClientConfig, TurnControlTransport},
    errors::{TurnClientError, TurnFailure},
    session::TurnClientSession,
};
use turn_server::server::TurnServer;
use utils::net::protocol::Protocol;
use webrtc_client::client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig};
use webrtc_server::{
    config::{IceTcp, WebRtcServerConfig},
    server::WebRtcServer,
};
use wire_codec::{ByteWriter, WireEncode};

#[path = "common/h264.rs"]
mod h264;
use h264::make_test_video_config;

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

struct EphemeralKey {
    sk: P256SigningKey,
    pub_sec1: Vec<u8>,
}

impl EphemeralKey {
    fn generate() -> Self {
        let mut raw = [0u8; 32];
        let sk = loop {
            rand::rng().fill_bytes(&mut raw);
            if let Ok(k) = P256SigningKey::from_bytes(&raw.into()) {
                break k;
            }
        };
        let pub_sec1 = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
        Self { sk, pub_sec1 }
    }

    fn pkcs8_der(&self) -> Vec<u8> {
        self.sk.to_pkcs8_der().unwrap().as_bytes().to_vec()
    }
}

impl PublicKeyData for EphemeralKey {
    fn der_bytes(&self) -> &[u8] {
        &self.pub_sec1
    }
    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ECDSA_P256_SHA256
    }
}

impl RcgenSigningKey for EphemeralKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        let sig: Signature = self.sk.sign(msg);
        Ok(sig.to_der().as_bytes().to_vec())
    }
}

fn pem_encode(label: &str, der: &[u8]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    format!("-----BEGIN {label}-----\n{b64}\n-----END {label}-----\n")
}

struct TestPki {
    ca_roots: Arc<RootCertStore>,
    cert_pem: String,
    key_pem: String,
    leaf_der: Vec<u8>,
    private_key_der: Vec<u8>,
    _dir: tempfile_dir::TempDir,
    cert_path: std::path::PathBuf,
    key_path: std::path::PathBuf,
}

mod tempfile_dir {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(prefix: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

impl TestPki {
    fn new(name: &str) -> Self {
        let ca_key = EphemeralKey::generate();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, format!("YAMS Test Root CA ({name})"));
        ca_params.distinguished_name = ca_dn;
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let now = time::OffsetDateTime::now_utc();
        ca_params.not_before = now - time::Duration::hours(1);
        ca_params.not_after = now + time::Duration::days(7);
        ca_params.serial_number = Some(vec![0x10, 0x20, 0x30, 0x40].into());
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_der = CertificateDer::from(ca_cert.der().to_vec());

        let leaf_key = EphemeralKey::generate();
        let mut leaf_params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        leaf_params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let mut leaf_dn = DistinguishedName::new();
        leaf_dn.push(DnType::CommonName, "localhost");
        leaf_params.distinguished_name = leaf_dn;
        leaf_params.is_ca = IsCa::NoCa;
        leaf_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        leaf_params.not_before = now - time::Duration::hours(1);
        leaf_params.not_after = now + time::Duration::days(2);
        leaf_params.serial_number = Some(vec![0x50, 0x60, 0x70, 0x80].into());
        let issuer = Issuer::new(ca_params, ca_key);
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let leaf_der = leaf_cert.der().to_vec();
        let private_key_der = leaf_key.pkcs8_der();
        let cert_pem = format!(
            "{}{}",
            pem_encode("CERTIFICATE", &leaf_der),
            pem_encode("CERTIFICATE", ca_der.as_ref())
        );
        let key_pem = pem_encode("PRIVATE KEY", &private_key_der);

        let dir = tempfile_dir::TempDir::new(&format!("yams-pki-{name}"));
        let cert_path = dir.path().join("cert.pem");
        let key_path = dir.path().join("key.pem");
        std::fs::write(&cert_path, &cert_pem).unwrap();
        std::fs::write(&key_path, &key_pem).unwrap();

        let mut ca_roots = RootCertStore::empty();
        ca_roots.add(ca_der).unwrap();

        Self {
            ca_roots: Arc::new(ca_roots),
            cert_pem,
            key_pem,
            leaf_der,
            private_key_der,
            _dir: dir,
            cert_path,
            key_path,
        }
    }

    fn client_tls(&self) -> ClientTlsConfig {
        ClientTlsConfig::with_roots(self.ca_roots.clone())
    }

    fn dtls_cert(&self) -> dimpl::DtlsCertificate {
        dimpl::DtlsCertificate {
            certificate: self.leaf_der.clone(),
            private_key: self.private_key_der.clone(),
        }
    }

    fn cert_source(&self) -> CertificateSource {
        CertificateSource::try_from((Some(self.cert_path.clone()), Some(self.key_path.clone())))
            .unwrap()
    }

    async fn acceptor(&self, alpn: Vec<Vec<u8>>) -> ServerTlsAcceptor {
        ServerTlsConfig::new(self.cert_source())
            .with_alpn(alpn)
            .prepare()
            .await
            .unwrap()
    }

    #[allow(deprecated)]
    fn bundle(&self) -> ValidatedCertBundle {
        let provider = rustls::crypto::ring::default_provider();
        ValidatedCertBundle::from_pem_slices(
            self.cert_pem.as_bytes(),
            self.key_pem.as_bytes(),
            &provider,
        )
        .unwrap()
    }
}

#[derive(Debug)]
struct TestTurnAuth;

impl StunCredentialProvider for TestTurnAuth {
    fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
        Box::pin(async move {
            match &request.credential {
                StunCredential {
                    username: Some(u), ..
                } if u == "alice" => Ok(StunDecision::Verify(StunSecret::long_term_from_password(
                    "alice",
                    "yams.local",
                    "nonce-393",
                    "secret",
                ))),
                _ => Err(StunAuthError::challenge("yams.local", "nonce-393")),
            }
        })
    }
}

fn spawn_h264_opus_publisher(
    tx: mpsc::Sender<MediaFrame>,
    repeat_ms: u64,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (sps, pps, idr, p, vcfg) = make_test_video_config();
        let afmt = AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        };
        if tx
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            })
            .await
            .is_err()
        {
            return;
        }
        if tx
            .send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            })
            .await
            .is_err()
        {
            return;
        }
        let mut idx = 0u64;
        loop {
            let ts_ms = idx * 40;
            let is_key = idx % 4 == 0;
            let nals = if is_key {
                vec![sps.clone(), pps.clone(), idr.clone()]
            } else {
                vec![p.clone()]
            };
            if tx
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if is_key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 { nal_units: nals },
                })
                .await
                .is_err()
            {
                break;
            }
            if tx
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from_static(b"\xfcTLS_OPUS_FRAME"),
                })
                .await
                .is_err()
            {
                break;
            }
            idx += 1;
            tokio::time::sleep(Duration::from_millis(repeat_ms)).await;
        }
    })
}

async fn send_tls_rtsp_request(stream: &mut RustlsClientStream<TcpStream>, raw: &str) -> String {
    stream.write_all(raw.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut buf = vec![0u8; 8192];
    let mut acc = Vec::new();
    loop {
        let n = stream.read(&mut buf).await.unwrap();
        assert!(n > 0, "unexpected EOF waiting for RTSPS response");
        acc.extend_from_slice(&buf[..n]);
        if let Some(pos) = acc.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = std::str::from_utf8(&acc[..pos]).unwrap();
            let content_len = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            if acc.len() >= pos + 4 + content_len {
                return String::from_utf8(acc).unwrap();
            }
        }
    }
}

fn test_rtmp_session_cfg() -> rtmp_server::config::RtmpSessionConfig {
    rtmp_server::config::RtmpSessionConfig {
        chunk_size: rtmp_server::config::ChunkSize::try_from(4096).unwrap(),
        write_timeout_ms: 10_000,
        read_timeout_ms: 10_000,
    }
}

#[tokio::test]
async fn rtmps_push_and_pull_verified_with_custom_ca() {
    let pki = TestPki::new("rtmps");
    let untrusted = TestPki::new("rtmps-untrusted");
    let _ = pki.bundle();

    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = pki.acceptor(Vec::new()).await;
    let srv = RtmpServer::new(
        listener,
        test_rtmp_session_cfg(),
        tx,
        AdmissionService::local_development(),
    )
    .with_tls(acceptor);
    tasks.start(|stop| srv.run_until(stop));

    let url = format!("rtmps://localhost:{port}/live/rtmps_e2e");

    // Untrusted CA MUST fail handshake.
    let (bad_tx, mut bad_rx) = mpsc::channel(8);
    drop(bad_tx);
    let bad_client = RtmpClient::new(RtmpClientConfig {
        tls: untrusted.client_tls(),
        connect_timeout: Duration::from_secs(3),
        ..Default::default()
    });
    assert!(bad_client.push(&url, &mut bad_rx, None).await.is_err());

    // Trusted CA push & pull.
    let (pub_tx, mut pub_rx) = mpsc::channel(64);
    let pub_client = RtmpClient::new(RtmpClientConfig {
        tls: pki.client_tls(),
        connect_timeout: Duration::from_secs(5),
        ..Default::default()
    });
    let publisher = spawn_h264_opus_publisher(pub_tx, 25);
    let push_url = url.clone();
    let push_task =
        tokio::spawn(async move { pub_client.push(&push_url, &mut pub_rx, None).await });

    let (mut sink, mut sub_rx) = frame_channel(64);
    let pull_client = RtmpClient::new(RtmpClientConfig {
        tls: pki.client_tls(),
        connect_timeout: Duration::from_secs(5),
        ..Default::default()
    });
    let pull_url = url.clone();
    let pull_task =
        tokio::spawn(async move { pull_client.pull_into_sink(&pull_url, &mut sink).await });

    let mut saw_video_cfg = false;
    let mut saw_video = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !(saw_video_cfg && saw_video) {
        let item = timeout(deadline - tokio::time::Instant::now(), sub_rx.recv())
            .await
            .expect("timed out waiting for RTMPS media")
            .expect("RTMPS pull closed");
        match item.frame {
            MediaFrame::VideoConfig { .. } => saw_video_cfg = true,
            MediaFrame::Video { .. } => saw_video = true,
            _ => {}
        }
    }

    publisher.abort();
    pull_task.abort();
    let push_report = timeout(Duration::from_secs(5), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(push_report.is_tls);
    assert!(push_report.frames_published > 0);
}

#[tokio::test]
async fn rtsps_sdes_srtp_tcp_udp_and_plain_udp_rejected() {
    let pki = TestPki::new("rtsps");
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = pki.acceptor(Vec::new()).await;
    let srv =
        RtspServer::new(listener, tx, AdmissionService::local_development()).with_tls(acceptor);
    tasks.start(|stop| srv.run_until(stop));

    let rtsps_url = format!("rtsps://localhost:{port}/live/rtsps_e2e");

    // 1. `RtspSrtpPolicy::Required` on plain `rtsp://` fails closed before dialing.
    let plain_cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            srtp: RtspSrtpPolicy::Required,
            ..Default::default()
        },
        ..Default::default()
    };
    let (mut dummy_sink, _) = frame_channel(4);
    assert!(matches!(
        RtspClient::new(plain_cfg)
            .pull_into_sink(
                &format!("rtsp://127.0.0.1:{port}/live/rtsps_e2e"),
                &mut dummy_sink
            )
            .await,
        Err(rtsp_client::errors::RtspClientError::UnsupportedTransport { .. })
    ));

    // 2. Push H264 + Opus over RTSPS + SDES SRTP (`TcpInterleaved`) with `MemoryTap`.
    let pub_tap = MemoryTap::new();
    let (pub_tx, mut pub_rx) = mpsc::channel(64);
    let publisher = spawn_h264_opus_publisher(pub_tx, 25);
    let pub_client = RtspClient::new(RtspClientConfig {
        tls: pki.client_tls(),
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::TcpInterleaved,
            srtp: RtspSrtpPolicy::Required,
            ..Default::default()
        },
        ..Default::default()
    })
    .with_tap(pub_tap.clone());
    let push_url = rtsps_url.clone();
    let push_task =
        tokio::spawn(async move { pub_client.push(&push_url, &mut pub_rx, None).await });

    // Wait for stream publication to be ready for DESCRIBE.
    let mut raw_stream = None;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(4) {
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let mut tls = RustlsClientStream::connect_with_tap(
            tcp,
            "localhost",
            pki.client_tls().build_rustls_config().unwrap(),
            &mut NoopTap,
        )
        .await
        .unwrap();
        let resp = send_tls_rtsp_request(
            &mut tls,
            &format!("DESCRIBE {rtsps_url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n"),
        )
        .await;
        if resp.starts_with("RTSP/1.0 200") {
            assert!(
                resp.contains("a=crypto:1 AEAD_AES_128_GCM")
                    && !resp.contains("a=crypto:2 AES_CM_128_HMAC_SHA1_80"),
                "expected single deterministic SDES crypto offer in DESCRIBE SDP: {resp}"
            );
            raw_stream = Some((tls, resp));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let (mut raw_tls, describe_resp) = raw_stream.expect("RTSPS DESCRIBE 200 OK");
    let control = describe_resp
        .lines()
        .find_map(|l| l.trim().strip_prefix("a=control:").filter(|c| *c != "*"))
        .unwrap_or("trackID=0");
    let setup_uri = if control.contains("://") {
        control.to_owned()
    } else {
        format!("{rtsps_url}/{control}")
    };
    let setup_resp = send_tls_rtsp_request(
        &mut raw_tls,
        &format!(
            "SETUP {setup_uri} RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP;unicast;client_port=50000-50001\r\n\r\n"
        ),
    )
    .await;
    assert!(
        setup_resp.starts_with("RTSP/1.0 461"),
        "expected 461 for plain RTP/AVP UDP on RTSPS, got: {setup_resp}"
    );
    drop(raw_tls);

    // 3. Pull over TCP interleaved AND UDP unicast with `RtspSrtpPolicy::Required`.
    for transport in [
        RtspTransportPreference::TcpInterleaved,
        RtspTransportPreference::UdpUnicast,
    ] {
        let sub_tap = MemoryTap::new();
        let (mut sink, mut sub_rx) = frame_channel(64);
        let sub_client = RtspClient::new(RtspClientConfig {
            tls: pki.client_tls(),
            engine: RtspClientEngineConfig {
                transport,
                srtp: RtspSrtpPolicy::Required,
                ..Default::default()
            },
            ..Default::default()
        })
        .with_tap(sub_tap.clone());
        let pull_url = rtsps_url.clone();
        let pull_task =
            tokio::spawn(async move { sub_client.pull_into_sink(&pull_url, &mut sink).await });

        let mut saw_video = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !saw_video {
            let item = timeout(deadline - tokio::time::Instant::now(), sub_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for RTSPS {transport:?} video"))
                .expect("RTSPS pull closed");
            if matches!(item.frame, MediaFrame::Video { .. }) {
                saw_video = true;
            }
        }
        pull_task.abort();

        // Confirm Tap redacts SDES `inline:` keys on both SDP and raw control captures,
        // and that `SETUP` negotiated `RTP/SAVP`.
        let mut saw_savp_setup = false;
        for (_, ev) in sub_tap.snapshot() {
            match ev {
                TapEvent::Signaling(TapSignalingEvent::Sdp { sdp_text, .. }) => {
                    if sdp_text.contains("a=crypto:") {
                        assert!(sdp_text.contains("inline:<redacted>"), "{sdp_text}");
                    }
                }
                TapEvent::Signaling(TapSignalingEvent::RtspControl { raw_bytes, .. }) => {
                    let text = String::from_utf8_lossy(&raw_bytes);
                    if text.contains("a=crypto:") {
                        assert!(text.contains("inline:<redacted>"), "{text}");
                    }
                    if text.contains("RTP/SAVP") {
                        saw_savp_setup = true;
                    }
                }
                _ => {}
            }
        }
        assert!(
            saw_savp_setup,
            "expected RTSPS SETUP control exchange to negotiate RTP/SAVP"
        );
    }

    for (_, ev) in pub_tap.snapshot() {
        if let TapEvent::Signaling(TapSignalingEvent::Sdp { sdp_text, .. }) = ev
            && sdp_text.contains("a=crypto:")
        {
            assert!(sdp_text.contains("inline:<redacted>"), "{sdp_text}");
        }
    }

    publisher.abort();
    let _ = timeout(Duration::from_secs(3), push_task).await;
    tasks.shutdown().await;
}

#[allow(deprecated)]
async fn h3_exchange_get(
    server_addr: SocketAddr,
    ca_roots: Arc<RootCertStore>,
    path: &str,
    stop_after_first_data: bool,
) -> (u16, Bytes) {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(ca_roots)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"h3".to_vec()];
    let quic_client_cfg =
        QuinnClientConfig::new(Arc::new(QuicClientConfig::try_from(tls_cfg).unwrap()));

    let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut endpoint = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
    let mut out_buf = Vec::new();
    let (_ch, mut conn) = endpoint
        .connect(Instant::now(), quic_client_cfg, server_addr, "localhost")
        .unwrap();

    let mut req_sid: Option<StreamId> = None;
    let mut rx_buf = BytesMut::new();
    let mut recv_udp = [0u8; 2048];
    let mut status_code: Option<u16> = None;
    let mut body = BytesMut::new();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "HTTP/3 GET {path} timed out");
        while let Some(t) = conn.poll_transmit(Instant::now(), 1, &mut out_buf) {
            socket
                .send_to(&out_buf[..t.size], t.destination)
                .await
                .unwrap();
            out_buf.clear();
        }
        while let Some(ev) = conn.poll_endpoint_events() {
            if let Some(ce) = endpoint.handle_event(_ch, ev) {
                conn.handle_event(ce);
            }
        }
        while let Some(ev) = conn.poll() {
            match ev {
                Event::Connected => {
                    let ctrl_sid = conn.streams().open(Dir::Uni).unwrap();
                    let init = H3Frame::encode_http3_control_stream_init();
                    conn.send_stream(ctrl_sid).write(&init).unwrap();

                    let sid = conn.streams().open(Dir::Bi).unwrap();
                    let headers = vec![
                        HeaderField::new(":method", "GET"),
                        HeaderField::new(":scheme", "https"),
                        HeaderField::new(":authority", "localhost"),
                        HeaderField::new(":path", path),
                    ];
                    let mut frame = BytesMut::new();
                    H3Frame::Headers(headers)
                        .encode(&mut ByteWriter::new(&mut frame))
                        .unwrap();
                    conn.send_stream(sid).write(&frame).unwrap();
                    conn.send_stream(sid).finish().unwrap();
                    req_sid = Some(sid);
                }
                Event::Stream(StreamEvent::Readable { id }) if Some(id) == req_sid => {
                    let mut recv = conn.recv_stream(id);
                    let mut reader = recv.read(true).unwrap();
                    let mut fin = false;
                    loop {
                        match reader.next(16 * 1024) {
                            Ok(Some(chunk)) => rx_buf.extend_from_slice(&chunk.bytes),
                            Ok(None) => {
                                fin = true;
                                break;
                            }
                            Err(quinn_proto::ReadError::Blocked) => break,
                            Err(err) => panic!("HTTP/3 read error for {path}: {err}"),
                        }
                    }
                    let _ = reader.finalize();
                    while let Ok(Some(h3_frame)) = H3Frame::try_decode(&mut rx_buf) {
                        match h3_frame {
                            H3Frame::Headers(fields) => {
                                if let Some(s) = fields
                                    .iter()
                                    .find(|f| f.name == ":status")
                                    .and_then(|f| f.value.parse::<u16>().ok())
                                {
                                    status_code = Some(s);
                                }
                            }
                            H3Frame::Data(data) => {
                                body.extend_from_slice(&data);
                                if stop_after_first_data
                                    && let Some(code) = status_code
                                    && !body.is_empty()
                                {
                                    return (code, body.freeze());
                                }
                            }
                            _ => {}
                        }
                    }
                    if fin && let Some(s) = status_code {
                        return (s, body.freeze());
                    }
                }
                Event::Stream(StreamEvent::Finished { .. }) if stop_after_first_data => {
                    if let Some(s) = status_code {
                        return (s, body.freeze());
                    }
                }
                Event::ConnectionLost { reason } => {
                    panic!("HTTP/3 connection lost for {path}: {reason}");
                }
                _ => {}
            }
        }
        // Drain any newly queued writes immediately.
        while let Some(t) = conn.poll_transmit(Instant::now(), 1, &mut out_buf) {
            socket
                .send_to(&out_buf[..t.size], t.destination)
                .await
                .unwrap();
            out_buf.clear();
        }
        let wait = conn
            .poll_timeout()
            .map(|t| {
                t.saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50))
            })
            .unwrap_or(Duration::from_millis(50));
        tokio::select! {
            _ = tokio::time::sleep(wait) => conn.handle_timeout(Instant::now()),
            res = socket.recv_from(&mut recv_udp) => {
                let (n, src) = res.unwrap();
                let mut resp = Vec::new();
                if let Some(quinn_proto::DatagramEvent::ConnectionEvent(_, ev)) = endpoint.handle(
                    Instant::now(),
                    src,
                    None,
                    None,
                    BytesMut::from(&recv_udp[..n]),
                    &mut resp,
                ) {
                    conn.handle_event(ev);
                }
            }
        }
    }
}

#[tokio::test]
async fn https_h1_h2_and_http3_live_delivery() {
    let pki = TestPki::new("https");
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);

    // Start live RTMP publisher so HTTP-FLV, HLS, and HTTP/3 share an active stream.
    let rtmp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rtmp_port = rtmp_listener.local_addr().unwrap().port();
    let rtmp_srv = RtmpServer::new(
        rtmp_listener,
        test_rtmp_session_cfg(),
        tx.clone(),
        AdmissionService::local_development(),
    );
    tasks.start(|stop| rtmp_srv.run_until(stop));

    let (pub_tx, mut pub_rx) = mpsc::channel(64);
    let publisher = spawn_h264_opus_publisher(pub_tx, 30);
    let push_url = format!("rtmp://127.0.0.1:{rtmp_port}/live/https_e2e");
    let push_task = tokio::spawn(async move {
        RtmpClient::new(RtmpClientConfig::default())
            .push(&push_url, &mut pub_rx, None)
            .await
    });

    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let https_addr = tcp.local_addr().unwrap();
    let port = https_addr.port();
    let udp = UdpSocket::bind(("127.0.0.1", port)).await.unwrap();
    let acceptor = pki
        .acceptor(vec![b"h2".to_vec(), b"http/1.1".to_vec()])
        .await;
    let h3_resolver = acceptor.resolver().clone();
    let info = ServerProtocolsInfo {
        version: "0.1.0".into(),
        http: Default::default(),
        https: ProtocolEndpointInfo {
            enabled: true,
            port,
        },
        http3: ProtocolEndpointInfo {
            enabled: true,
            port,
        },
        rtmp: ProtocolEndpointInfo {
            enabled: true,
            port: rtmp_port,
        },
        rtmps: Default::default(),
        rtsp: Default::default(),
        rtsps: Default::default(),
        webrtc_udp: Default::default(),
        moq: Default::default(),
        srt: Default::default(),
        rist: Default::default(),
        gb28181: Default::default(),
        monitoring: None,
    };
    let http_srv =
        HttpServer::try_new(tcp, tx.clone(), None, AdmissionService::local_development())
            .unwrap()
            .with_tls(acceptor)
            .with_protocols_info(info);
    let h3_srv =
        PreparedHttp3Server::from_resolver(udp, h3_resolver, http_srv.context().clone()).unwrap();
    tasks.start(|stop| http_srv.run_until(stop));
    tasks.start(|stop| h3_srv.run_until(stop));

    let stream_id = stream_types::StreamIdentifier::new("live".into(), "https_e2e".into()).unwrap();
    let reg_deadline = Instant::now() + Duration::from_secs(5);
    while tx.describe_layer(&stream_id, None).await.is_err() {
        assert!(
            Instant::now() < reg_deadline,
            "timed out waiting for https_e2e stream registration"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let http_cfg = HttpClientConfig {
        tls: pki.client_tls(),
        connect_timeout: Duration::from_secs(5),
        ..Default::default()
    };

    // 1. Native HTTP/1.1 over TLS.
    let ep_h1 = HttpEndpoint {
        is_tls: true,
        host: "localhost".into(),
        port,
        host_header: format!("localhost:{port}"),
        path_and_query: "/rest/v1/hello".into(),
    };
    let mut h1 = NativeHttp1Backend::connect(
        &ep_h1,
        &http_cfg.tls,
        Duration::from_secs(5),
        Arc::new(Mutex::new(NoopTap)),
    )
    .await
    .unwrap();
    let head = h1
        .send_request(
            HttpRequest::new(HttpMethod::Get, "/rest/v1/hello")
                .with_header("Host", format!("localhost:{port}"))
                .with_header("Connection", "close"),
        )
        .await
        .unwrap();
    assert_eq!(head.status, 200);
    let _ = h1.collect_body(65536).await.unwrap();

    // 2. Hyper HTTP/2 over TLS (`ALPN: h2`).
    let ep_h2 = HttpEndpoint {
        is_tls: true,
        host: "localhost".into(),
        port,
        host_header: format!("localhost:{port}"),
        path_and_query: "/rest/v1/server-info".into(),
    };
    let mut h2 = HyperHttpBackend::connect(
        &ep_h2,
        &http_cfg.tls,
        Duration::from_secs(5),
        Arc::new(Mutex::new(NoopTap)),
    )
    .await
    .unwrap();
    let head = h2
        .send_request(
            HttpRequest::new(HttpMethod::Get, "/rest/v1/server-info")
                .with_header("Host", format!("localhost:{port}")),
        )
        .await
        .unwrap();
    assert_eq!(head.status, 200);
    let body = h2.collect_body(65536).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["https"]["enabled"], true);
    assert_eq!(json["http3"]["enabled"], true);
    assert_eq!(json["http"]["enabled"], false);
    assert_eq!(
        json["http_media"]["playback"],
        serde_json::json!(["httpflv", "httpfmp4", "hls", "dash", "hls-ts", "dash-isoff"])
    );
    assert_eq!(json["http_media"]["publish"], serde_json::json!(["cmaf"]));

    // 3. HTTP-FLV & HLS live playback over HTTPS/H2. The requests above
    // exercise the DNS SAN. Use the listener's IP SAN here so each manifest,
    // init and part fetch need not first connect to an unbound ::1 on Windows.
    let (mut flv_sink, mut flv_rx) = frame_channel(64);
    let flv_url = url::Url::parse(&format!(
        "https://{https_addr}/live_stream/v1/live/https_e2e.flv?flv=enhanced"
    ))
    .unwrap();
    let flv_cfg = HttpFlvClientConfig {
        http: http_cfg.clone(),
        ..Default::default()
    };
    let flv_task = tokio::spawn(async move {
        HttpFlvClient::<HyperHttpBackend>::new(flv_cfg)
            .pull_into_sink(&flv_url, &mut flv_sink)
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let item = timeout(deadline - tokio::time::Instant::now(), flv_rx.recv())
            .await
            .expect("HTTPS-FLV timed out")
            .expect("HTTPS-FLV closed");
        if matches!(item.frame, MediaFrame::Video { .. }) {
            break;
        }
    }
    flv_task.abort();

    let (mut hls_sink, mut hls_rx) = frame_channel(64);
    let hls_url = url::Url::parse(&format!(
        "https://{https_addr}/hls/v1/live/https_e2e/master.m3u8"
    ))
    .unwrap();
    let hls_cfg = HlsClientConfig {
        http: http_cfg.clone(),
        low_latency: true,
        ..Default::default()
    };
    let mut hls_task = tokio::spawn(async move {
        HlsClient::<HyperHttpBackend>::new(hls_cfg)
            .pull_into_sink(&hls_url, &mut hls_sink)
            .await
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        tokio::select! {
            res = &mut hls_task => panic!("HTTPS-HLS task exited early: {res:?}"),
            item = timeout(deadline - tokio::time::Instant::now(), hls_rx.recv()) => {
                let item = item
                    .expect("HTTPS-HLS timed out")
                    .expect("HTTPS-HLS closed");
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    break;
                }
            }
        }
    }
    hls_task.abort();

    // 4. HTTP/3 (`quinn-proto`) over QUIC/UDP: REST + streaming FLV.
    let h3_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    let (h3_status, h3_body) =
        h3_exchange_get(h3_addr, pki.ca_roots.clone(), "/rest/v1/hello", false).await;
    assert_eq!(h3_status, 200);
    assert!(!h3_body.is_empty());

    let (flv_h3_status, flv_h3_body) = h3_exchange_get(
        h3_addr,
        pki.ca_roots.clone(),
        "/live_stream/v1/live/https_e2e.flv?flv=enhanced",
        true,
    )
    .await;
    assert_eq!(flv_h3_status, 200);
    assert!(
        flv_h3_body.starts_with(b"FLV\x01"),
        "unexpected H3 FLV bytes: {:?}",
        &flv_h3_body[..flv_h3_body.len().min(8)]
    );

    publisher.abort();
    push_task.abort();
}

#[tokio::test]
async fn stuns_turns_tls_dtls_and_rfc6062_relay_semantics() {
    let pki = TestPki::new("stun-turn");
    let untrusted = TestPki::new("stun-turn-untrusted");
    let stop = CancellationToken::new();

    // 1. STUNS over TLS-TCP and DTLS-UDP.
    let stun_tcp = STUNServer::new(
        Protocol::Tcp,
        "127.0.0.1:0".parse().unwrap(),
        Arc::new(OpenBinding),
    )
    .with_tls(pki.acceptor(Vec::new()).await)
    .bind()
    .await
    .unwrap();
    let stun_tcp_addr = stun_tcp.local_addr().unwrap();
    let stun_tcp_task = tokio::spawn(stun_tcp.serve(stop.clone()));

    let stun_udp = STUNServer::new(
        Protocol::Udp,
        "127.0.0.1:0".parse().unwrap(),
        Arc::new(OpenBinding),
    )
    .with_dtls(pki.dtls_cert())
    .bind()
    .await
    .unwrap();
    let stun_udp_addr = stun_udp.local_addr().unwrap();
    let stun_udp_task = tokio::spawn(stun_udp.serve(stop.clone()));

    for (proto, addr) in [
        (Protocol::Tcp, stun_tcp_addr),
        (Protocol::Udp, stun_udp_addr),
    ] {
        let res = StunClient::new(proto, "127.0.0.1:0".parse().unwrap())
            .with_tls("localhost", pki.client_tls())
            .binding_request(addr)
            .await
            .unwrap();
        assert_eq!(res.mapped_addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        assert!(
            StunClient::new(proto, "127.0.0.1:0".parse().unwrap())
                .with_tls("localhost", untrusted.client_tls())
                .binding_request(addr)
                .await
                .is_err()
        );
    }

    // 2. TURNS over DTLS-UDP (UDP peer echo).
    let turn_udp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_udp_addr = turn_udp_sock.local_addr().unwrap();
    let turn_dtls_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TestTurnAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
    .with_dtls(pki.dtls_cert());
    let turn_dtls_task = tokio::spawn(turn_dtls_srv.from_udp(turn_udp_sock).serve(stop.clone()));

    let mut dtls_cfg = TurnClientConfig::new(turn_udp_addr, "alice", "secret");
    dtls_cfg.control_transport = TurnControlTransport::Dtls;
    dtls_cfg.server_name = Some("localhost".into());
    dtls_cfg.tls = pki.client_tls();
    let (dtls_handle, mut dtls_rx, dtls_session) =
        TurnClientSession::allocate("127.0.0.1:0".parse().unwrap(), dtls_cfg)
            .await
            .unwrap();
    let dtls_driver = tokio::spawn(dtls_session.run());
    let udp_echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let udp_echo_addr = udp_echo.local_addr().unwrap();
    let payload = Bytes::from_static(b"TURNS_DTLS_PING");
    dtls_handle
        .send_to_peer(udp_echo_addr, payload.clone())
        .await
        .unwrap();
    let mut ubuf = [0u8; 2048];
    let (n, src) = timeout(Duration::from_secs(3), udp_echo.recv_from(&mut ubuf))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&ubuf[..n], payload.as_ref());
    udp_echo.send_to(&ubuf[..n], src).await.unwrap();
    let msg = timeout(Duration::from_secs(3), dtls_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(msg.payload, payload);
    let _ = dtls_handle.deallocate().await;
    dtls_driver.abort();

    // 3. TURNS over TLS-TCP with RFC 6062 (`403`, `446`, outbound echo, inbound `CONNECTION-ATTEMPT`).
    let turn_tcp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let turn_tcp_addr = turn_tcp_listener.local_addr().unwrap();
    let turn_tls_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TestTurnAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
    .with_tls(pki.acceptor(Vec::new()).await);
    let turn_tls_task = tokio::spawn(turn_tls_srv.from_tcp(turn_tcp_listener).serve(stop.clone()));

    let mut tcp_cfg = TurnClientConfig::new(turn_tcp_addr, "alice", "secret");
    tcp_cfg.control_transport = TurnControlTransport::Tls;
    tcp_cfg.parameters.requested_transport = TCP::PROTOCOL;
    tcp_cfg.server_name = Some("localhost".into());
    tcp_cfg.tls = pki.client_tls();
    let (handle, mut attempts_rx, session) =
        TurnClientSession::allocate_tcp_with_tap("127.0.0.1:0".parse().unwrap(), tcp_cfg, NoopTap)
            .await
            .unwrap();
    let driver = tokio::spawn(session.run());

    let peer_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let peer_addr = peer_listener.local_addr().unwrap();

    // Unpermitted CONNECT -> 403.
    let err = handle
        .connect_peer(peer_addr)
        .await
        .err()
        .expect("expected 403");
    assert!(
        matches!(
            err,
            TurnClientError::Protocol(TurnFailure::Rejected { status: 403, .. })
        ),
        "unexpected error: {err:?}"
    );

    // Permit, outbound CONNECT, echo, duplicate CONNECT -> 446.
    handle.create_permission(peer_addr.ip()).await.unwrap();
    let accept_task = tokio::spawn(async move {
        let (mut s, _) = peer_listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).await.unwrap();
        s.write_all(&buf[..n]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
    });
    let mut outbound = handle.connect_peer(peer_addr).await.unwrap();
    outbound.write_all(b"RFC6062_OUT").await.unwrap();
    outbound.flush().await.unwrap();
    let mut reply = [0u8; 11];
    outbound.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"RFC6062_OUT");

    let dup_err = handle
        .connect_peer(peer_addr)
        .await
        .err()
        .expect("expected 446");
    assert!(
        matches!(
            dup_err,
            TurnClientError::Protocol(TurnFailure::Rejected { status: 446, .. })
        ),
        "unexpected duplicate error: {dup_err:?}"
    );
    drop(outbound);
    accept_task.await.unwrap();

    // Inbound peer -> CONNECTION-ATTEMPT -> `bind_tcp_peer` echo.
    let relayed_addr = handle.relayed_addr();
    let inbound_peer = tokio::spawn(async move {
        let mut s = TcpStream::connect(relayed_addr).await.unwrap();
        s.write_all(b"RFC6062_IN").await.unwrap();
        let mut buf = [0u8; 10];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"RFC6062_IN");
    });
    let attempt = timeout(Duration::from_secs(3), attempts_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let mut inbound = handle.bind_tcp_peer(attempt.connection_id).await.unwrap();
    let mut in_buf = [0u8; 10];
    inbound.read_exact(&mut in_buf).await.unwrap();
    assert_eq!(&in_buf, b"RFC6062_IN");
    inbound.write_all(&in_buf).await.unwrap();
    inbound.flush().await.unwrap();
    inbound_peer.await.unwrap();

    let _ = handle.deallocate().await;
    driver.abort();
    stop.cancel();
    let _ = stun_tcp_task.await;
    let _ = stun_udp_task.await;
    let _ = turn_dtls_task.await;
    let _ = turn_tls_task.await;
}

#[tokio::test]
async fn webrtc_full_ice_relay_only_over_turns_tls_and_dtls() {
    let pki = TestPki::new("webrtc-turns");

    for use_dtls in [false, true] {
        let center = StreamCenter::new();
        let tx = center.handle();
        let mut tasks = ServiceTasks::new(center);

        let turn_cfg = if use_dtls {
            let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            let addr = sock.local_addr().unwrap();
            let srv = TurnServer::new(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
                Arc::new(TestTurnAuth),
            )
            .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
            .with_dtls(pki.dtls_cert());
            tasks.start(|stop| srv.from_udp(sock).serve(stop));
            IceServerConfig::turn(format!("turns:{addr}?transport=udp"), "alice", "secret")
        } else {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let acceptor = pki.acceptor(Vec::new()).await;
            let srv = TurnServer::new(
                SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
                Arc::new(TestTurnAuth),
            )
            .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
            .with_tls(acceptor);
            tasks.start(|stop| srv.from_tcp(listener).serve(stop));
            IceServerConfig::turn(format!("turns:{addr}?transport=tcp"), "alice", "secret")
        };

        let webrtc_srv = WebRtcServer::new(
            WebRtcServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                candidate_ips: webrtc_server::config::CandidateIps::Explicit(
                    vec![IpAddr::V4(Ipv4Addr::LOCALHOST)].try_into().unwrap(),
                ),
                announced_ips: None,
                ice_mode: IceMode::Full,
                ice_tcp: IceTcp::Disabled,
                allow_tcp_fallback: false,
                require_dual_stack: false,
                ice_timeout_ms: 10_000,
                ice_servers: vec![turn_cfg.clone()].try_into().unwrap(),
                ice_tls: pki.client_tls(),
            },
            tx.clone(),
        )
        .prepare()
        .await
        .unwrap();
        let signaling = webrtc_srv.signaling();
        tasks.start(|stop| webrtc_srv.run_until(stop));

        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let https_port = http_listener.local_addr().unwrap().port();
        let https_acceptor = pki
            .acceptor(vec![b"h2".to_vec(), b"http/1.1".to_vec()])
            .await;
        let http_srv = HttpServer::try_new(
            http_listener,
            tx.clone(),
            Some(signaling),
            AdmissionService::local_development(),
        )
        .unwrap()
        .with_tls(https_acceptor)
        .with_client_ice_servers(vec![turn_cfg]);
        tasks.start(|stop| http_srv.run_until(stop));

        let stream = if use_dtls { "turns_dtls" } else { "turns_tls" };
        let http_cfg = HttpClientConfig {
            tls: pki.client_tls(),
            connect_timeout: Duration::from_secs(5),
            ..Default::default()
        };
        let relay_cfg = WebRtcClientConfig {
            http: http_cfg,
            transport_policy: IceTransportPolicy::RelayOnly,
            preflight_options: true,
            want_video: false,
            want_audio: true,
            ..Default::default()
        };

        let (pub_tx, pub_rx) = mpsc::channel(32);
        let pub_task = tokio::spawn({
            let cfg = relay_cfg.clone();
            let url = format!("https://localhost:{https_port}/webrtc/v1/whip/live/{stream}");
            async move { WebRtcClient::new(cfg).push(&url, pub_rx, None).await }
        });
        let publisher = tokio::spawn(async move {
            let afmt = AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            };
            let _ = pub_tx
                .send(MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: afmt,
                    config: Box::new(AudioConfig::Opus(OpusConfig::default())),
                })
                .await;
            let mut opus_payload = vec![0xfc];
            opus_payload.extend_from_slice(b"FULL_TURNS_OPUS");
            let opus_payload = Bytes::from(opus_payload);
            let mut ts = 0u64;
            loop {
                if pub_tx
                    .send(MediaFrame::Audio {
                        frame_info: AudioFrameInfo::new(
                            AudioCodecCommon::OPUS,
                            FrameType::CodedFrames,
                            SampleRate::Hz48000,
                            SampleFormat::S16,
                            ChannelLayout::Stereo,
                            ts * 1_000_000,
                        ),
                        payload: opus_payload.clone(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                ts += 20;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });

        let stream_id = stream_types::StreamIdentifier::new("live".into(), stream.into()).unwrap();
        let reg_deadline = Instant::now() + Duration::from_secs(10);
        while tx.describe_layer(&stream_id, None).await.is_err() {
            if pub_task.is_finished() {
                panic!(
                    "WHIP publisher for {stream} exited before registering stream: {:?}",
                    pub_task.await
                );
            }
            assert!(
                Instant::now() < reg_deadline,
                "timed out waiting for WHIP {stream} registration"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let (mut sub_sink, mut sub_rx) = frame_channel(32);
        let sub_task = tokio::spawn({
            let cfg = relay_cfg;
            let url = format!("https://localhost:{https_port}/webrtc/v1/whep/live/{stream}");
            async move {
                WebRtcClient::new(cfg)
                    .pull_into_sink(&url, &mut sub_sink, None)
                    .await
            }
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
        let mut got_opus = false;
        while !got_opus {
            let item = timeout(deadline - tokio::time::Instant::now(), sub_rx.recv())
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for {stream} Opus relay frame"))
                .expect("WHEP pull closed");
            if let MediaFrame::Audio { payload, .. } = item.frame
                && payload.as_ref().ends_with(b"FULL_TURNS_OPUS")
            {
                got_opus = true;
            }
        }

        publisher.abort();
        sub_task.abort();
        pub_task.abort();
    }
}
