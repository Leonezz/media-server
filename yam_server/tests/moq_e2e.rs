use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use http_server::{
    config::{HttpServerConfig, MoqEndpointInfo, ProtocolEndpointInfo, ServerProtocolsInfo},
    server::HttpServer,
};
use moq_formats::{
    codec_id::WebCodecsCodec,
    loc::{LOC_MICROSECOND_TIMESCALE, LocProperty, VideoFrameMarking},
    msf::{
        MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument, MsfPackaging, MsfTrack, MsfTrackRole,
    },
    primitives::{
        ALPN_H3, ALPN_MOQT, FullTrackName, GroupId, Location, ObjectId, PublisherPriority,
        RequestId, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{
            FetchHeader, FetchObjectRecord, ObjectStatus, SubgroupHeader, SubgroupIdMode,
            SubgroupObjectRecord, UniStreamHeader,
        },
        messages::{
            ControlStreamMessage, FetchMode, FetchRequest, PublishRequest, RequestStreamMessage,
            SetupMessage, SubscribeRequest,
        },
        params::{GroupOrder, SetupOption},
    },
    webtransport::{
        H3Frame, H3UniStreamType, qpack::HeaderField, write_wt_bi_header, write_wt_uni_header,
    },
};
use moq_server::{config::MoqServerConfig, server::MoqServer};
use observability::ObservabilityHub;
use quinn_proto::{
    ClientConfig as QuinnClientConfig, Connection, ConnectionHandle, DatagramEvent, Dir, Endpoint,
    EndpointConfig, StreamId,
};
use rustls::{
    ClientConfig as RustlsClientConfig, DigitallySignedStruct, Error as TlsError, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
use server_utils::service_bus::ServiceBus;
use stream_center::{
    events::{EndpointInfo, StreamCenterEvent, StreamTrackIds},
    gop::MediaFrame,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol, StreamIdentifier},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    sync::oneshot,
    time::timeout,
};
use tokio_util::bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireEncodeWith};

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xc0, 0xf1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9a, 0x24, 0x6c];

fn make_test_video_config() -> VideoConfig {
    let sps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    VideoConfig::from(AvcDecoderConfigurationRecord::from((&sps, &pps)))
}

fn make_annexb_idr_with_sps_pps() -> Bytes {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_SPS_NALU);
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_PPS_NALU);
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_IDR_NALU);
    Bytes::from(buf)
}

fn make_annexb_p_frame() -> Bytes {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0, 0, 0, 1]);
    buf.extend_from_slice(TEST_NON_IDR_NALU);
    Bytes::from(buf)
}

#[derive(Debug)]
struct CertSha256PinVerifier {
    expected_sha256_hex: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for CertSha256PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = utils::crypto::hash::sha256_hash(end_entity.as_ref());
        let actual: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        if actual == self.expected_sha256_hex {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(format!(
                "certificate SHA-256 mismatch: expected {}, got {}",
                self.expected_sha256_hex, actual
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

async fn http_get_json(port: u16, path: &str) -> serde_json::Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let resp_str = String::from_utf8(resp).unwrap();
    let (head, body) = resp_str.split_once("\r\n\r\n").unwrap();
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "unexpected HTTP head: {head}"
    );
    serde_json::from_str(body).unwrap()
}

/// Lightweight real-UDP `quinn_proto` MoQ test client supporting both Raw QUIC (`ALPN: moqt`)
/// and WebTransport over HTTP/3 (`ALPN: h3`).
struct TestQuicMoqClient {
    udp: UdpSocket,
    ep: Endpoint,
    ch: ConnectionHandle,
    conn: Connection,
    is_webtransport: bool,
    wt_connect_sid: Option<StreamId>,
    stream_rx_bufs: HashMap<StreamId, BytesMut>,
}

impl TestQuicMoqClient {
    #[allow(deprecated)]
    async fn connect(
        server_addr: SocketAddr,
        alpn: &[u8],
        pinned_sha256: &str,
        path: &str,
    ) -> Self {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut ep = Endpoint::new(Arc::new(EndpointConfig::default()), None, true, None);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = RustlsClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(CertSha256PinVerifier {
                expected_sha256_hex: pinned_sha256.to_owned(),
                provider,
            }))
            .with_no_client_auth();
        tls.alpn_protocols = vec![alpn.to_vec()];
        let quic_crypto =
            quinn_proto::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls)).unwrap();
        let client_cfg = QuinnClientConfig::new(Arc::new(quic_crypto));

        let now = Instant::now();
        let (ch, conn) = ep
            .connect(now, client_cfg, server_addr, "localhost")
            .unwrap();

        let mut client = Self {
            udp,
            ep,
            ch,
            conn,
            is_webtransport: alpn == ALPN_H3,
            wt_connect_sid: None,
            stream_rx_bufs: HashMap::new(),
        };

        // Complete TLS 1.3 QUIC handshake
        let mut connected = false;
        while !connected {
            let events = client.step_io().await;
            if events
                .iter()
                .any(|e| matches!(e, quinn_proto::Event::Connected))
            {
                connected = true;
            }
        }

        // Send MOQT SETUP (and H3 Extended CONNECT if WebTransport)
        let setup_bytes = ControlStreamMessage::Setup(SetupMessage {
            options: vec![
                SetupOption::Path(path.to_owned()),
                SetupOption::MoqtImplementation("yams-e2e-client".to_owned()),
            ],
        })
        .encode_to_bytes()
        .unwrap();

        let ctrl_sid = if client.is_webtransport {
            let h3_ctrl_uni = client.conn.streams().open(Dir::Uni).unwrap();
            client
                .conn
                .send_stream(h3_ctrl_uni)
                .write(&H3Frame::encode_server_control_stream_init())
                .unwrap();

            let connect_bi = client.conn.streams().open(Dir::Bi).unwrap();
            client.wt_connect_sid = Some(connect_bi);
            let h3_req = H3Frame::Headers(vec![
                HeaderField::new(":method", "CONNECT"),
                HeaderField::new(":protocol", "webtransport"),
                HeaderField::new(":scheme", "https"),
                HeaderField::new(":authority", format!("127.0.0.1:{}", server_addr.port())),
                HeaderField::new(":path", path),
                HeaderField::new("wt-available-protocols", "\"moqt-23\""),
            ])
            .encode_to_bytes()
            .unwrap();
            client.conn.send_stream(connect_bi).write(&h3_req).unwrap();

            let wt_ctrl = client.conn.streams().open(Dir::Bi).unwrap();
            let mut framed = BytesMut::new();
            write_wt_bi_header(u64::from(connect_bi), &mut ByteWriter::new(&mut framed)).unwrap();
            framed.extend_from_slice(&setup_bytes);
            client.conn.send_stream(wt_ctrl).write(&framed).unwrap();
            wt_ctrl
        } else {
            let raw_ctrl = client.conn.streams().open(Dir::Bi).unwrap();
            client
                .conn
                .send_stream(raw_ctrl)
                .write(&setup_bytes)
                .unwrap();
            raw_ctrl
        };

        // Wait for Server SETUP reply on `ctrl_sid`
        loop {
            client.step_io().await;
            if let Some(buf) = client.stream_rx_bufs.get_mut(&ctrl_sid)
                && let Some(ControlStreamMessage::Setup(_)) =
                    ControlStreamMessage::try_decode(buf).unwrap()
            {
                break;
            }
        }

        client
    }

    async fn step_io(&mut self) -> Vec<quinn_proto::Event> {
        let mut tx_buf = Vec::with_capacity(65536);
        let now = Instant::now();
        loop {
            tx_buf.clear();
            let Some(tx) = self.conn.poll_transmit(now, 1, &mut tx_buf) else {
                break;
            };
            self.udp
                .send_to(&tx_buf[..tx.size], tx.destination)
                .await
                .unwrap();
        }

        let mut rx_pkt = vec![0u8; 65536];
        let mut resp_buf = Vec::with_capacity(4096);
        let local_ip = self.udp.local_addr().ok().map(|a| a.ip());

        if let Ok(Ok((n, src))) =
            timeout(Duration::from_millis(8), self.udp.recv_from(&mut rx_pkt)).await
        {
            let now = Instant::now();
            let data = BytesMut::from(&rx_pkt[..n]);
            if let Some(DatagramEvent::ConnectionEvent(_, cev)) =
                self.ep
                    .handle(now, src, local_ip, None, data, &mut resp_buf)
            {
                self.conn.handle_event(cev);
            }
            // Drain any extra queued datagrams immediately
            while let Ok((n2, src2)) = self.udp.try_recv_from(&mut rx_pkt) {
                resp_buf.clear();
                let d2 = BytesMut::from(&rx_pkt[..n2]);
                if let Some(DatagramEvent::ConnectionEvent(_, cev)) =
                    self.ep
                        .handle(Instant::now(), src2, local_ip, None, d2, &mut resp_buf)
                {
                    self.conn.handle_event(cev);
                }
            }
        } else {
            self.conn.handle_timeout(Instant::now());
        }

        while let Some(ep_ev) = self.conn.poll_endpoint_events() {
            if let Some(rev) = self.ep.handle_event(self.ch, ep_ev) {
                self.conn.handle_event(rev);
            }
        }

        let mut events = Vec::new();
        while let Some(ev) = self.conn.poll() {
            match ev {
                quinn_proto::Event::Stream(quinn_proto::StreamEvent::Opened { dir }) => {
                    while let Some(sid) = self.conn.streams().accept(dir) {
                        self.drain_stream(sid);
                    }
                }
                quinn_proto::Event::Stream(quinn_proto::StreamEvent::Readable { id }) => {
                    self.drain_stream(id);
                }
                _ => {}
            }
            events.push(ev);
        }

        // Also flush any ACK/response transmits immediately
        let now2 = Instant::now();
        loop {
            tx_buf.clear();
            let Some(tx) = self.conn.poll_transmit(now2, 1, &mut tx_buf) else {
                break;
            };
            self.udp
                .send_to(&tx_buf[..tx.size], tx.destination)
                .await
                .unwrap();
        }

        events
    }

    fn drain_stream(&mut self, sid: StreamId) {
        let mut rs = self.conn.recv_stream(sid);
        let Ok(mut chunks) = rs.read(true) else {
            return;
        };
        while let Ok(Some(chunk)) = chunks.next(65536) {
            self.stream_rx_bufs
                .entry(sid)
                .or_default()
                .extend_from_slice(&chunk.bytes);
        }
        let _ = chunks.finalize();
    }

    fn open_moqt_bi(&mut self) -> StreamId {
        let sid = self.conn.streams().open(Dir::Bi).unwrap();
        if let Some(wt_sid) = self.wt_connect_sid {
            let mut hdr = BytesMut::new();
            write_wt_bi_header(u64::from(wt_sid), &mut ByteWriter::new(&mut hdr)).unwrap();
            self.conn.send_stream(sid).write(&hdr).unwrap();
        }
        sid
    }

    fn open_moqt_uni(&mut self) -> StreamId {
        let sid = self.conn.streams().open(Dir::Uni).unwrap();
        if let Some(wt_sid) = self.wt_connect_sid {
            let mut hdr = BytesMut::new();
            write_wt_uni_header(u64::from(wt_sid), &mut ByteWriter::new(&mut hdr)).unwrap();
            self.conn.send_stream(sid).write(&hdr).unwrap();
        }
        sid
    }

    async fn send_request_and_wait_reply(
        &mut self,
        msg: RequestStreamMessage,
    ) -> (StreamId, RequestStreamMessage) {
        let sid = self.open_moqt_bi();
        let raw = msg.encode_to_bytes().unwrap();
        self.conn.send_stream(sid).write(&raw).unwrap();

        loop {
            self.step_io().await;
            if let Some(buf) = self.stream_rx_bufs.get_mut(&sid)
                && let Some(reply) = RequestStreamMessage::try_decode(buf).unwrap()
            {
                return (sid, reply);
            }
        }
    }

    fn send_subgroup_objects(
        &mut self,
        alias: TrackAlias,
        group_id: GroupId,
        prio: PublisherPriority,
        objects: &[(u64, Vec<LocProperty>, Bytes)],
        finish: bool,
    ) {
        let sid = self.open_moqt_uni();
        let mut buf = BytesMut::new();
        let has_props = objects.iter().any(|(_, p, _)| !p.is_empty());
        {
            let mut writer = ByteWriter::new(&mut buf);
            SubgroupHeader {
                track_alias: alias,
                group_id,
                subgroup_id_mode: SubgroupIdMode::Zero,
                publisher_priority: Some(prio),
                has_properties: has_props,
                end_of_group_on_fin: finish,
            }
            .encode(&mut writer)
            .unwrap();

            let mut prev_id: Option<u64> = None;
            for (oid, props, payload) in objects {
                let delta = match prev_id {
                    None => *oid,
                    Some(p) => oid - p - 1,
                };
                prev_id = Some(*oid);
                SubgroupObjectRecord {
                    object_id_delta: delta,
                    properties: props.clone(),
                    status: ObjectStatus::Normal,
                    payload: payload.clone(),
                }
                .encode_with(&mut writer, has_props)
                .unwrap();
            }
        }

        let mut ss = self.conn.send_stream(sid);
        ss.write(&buf).unwrap();
        if finish {
            let _ = ss.finish();
        }
    }
}

type DecodedUniStreams = (
    Vec<(SubgroupHeader, Vec<SubgroupObjectRecord>)>,
    Vec<(FetchHeader, Vec<FetchObjectRecord>)>,
);

/// Decode all received complete unidirectional MOQT Subgroup & Fetch streams in `client.stream_rx_bufs`.
fn collect_decoded_uni_streams(client: &TestQuicMoqClient) -> DecodedUniStreams {
    let mut subgroups = Vec::new();
    let mut fetches = Vec::new();

    for (&sid, raw_buf) in &client.stream_rx_bufs {
        if sid.dir() != Dir::Uni || sid.initiator() == quinn_proto::Side::Client {
            continue;
        }
        let mut slice = raw_buf.clone();
        if client.is_webtransport {
            let mut peek = ByteReader::from_slice(&slice[..]);
            let start_len = peek.remaining();
            let Some(stype) = peek.try_read_quic_varint() else {
                continue;
            };
            if H3UniStreamType::from_wire(stype) != H3UniStreamType::WebTransport {
                continue;
            }
            let Some(_wt_sid) = peek.try_read_quic_varint() else {
                continue;
            };
            slice.advance(start_len - peek.remaining());
        }
        let Ok(Some(hdr)) = UniStreamHeader::try_decode(&mut slice) else {
            continue;
        };
        match hdr {
            UniStreamHeader::Subgroup(sh) => {
                let mut objs = Vec::new();
                while let Ok(Some(o)) =
                    SubgroupObjectRecord::try_decode(sh.has_properties, &mut slice)
                {
                    objs.push(o);
                }
                if !objs.is_empty() {
                    subgroups.push((sh, objs));
                }
            }
            UniStreamHeader::Fetch(fh) => {
                let mut objs = Vec::new();
                while let Ok(Some(o)) = FetchObjectRecord::try_decode(&mut slice) {
                    objs.push(o);
                }
                if !objs.is_empty() {
                    fetches.push((fh, objs));
                }
            }
        }
    }

    (subgroups, fetches)
}

#[test]
fn test_example_config_parses_moq_section() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{manifest_dir}/../config/config.example.ini");
    let cfg = yam_server::config::AppConfig::new(Some(path)).unwrap();
    cfg.validate().unwrap();
    let dbg = format!("{cfg:?}");
    assert!(dbg.contains("webtransport_path: \"/moq\""));
    assert!(dbg.contains("port: 4443"));
}

#[tokio::test]
async fn test_moq_native_quic_and_webtransport_e2e_with_fetch_and_observability() {
    let (obs_hub, _obs_layer) = ObservabilityHub::with_defaults();
    let mut stream_center = StreamCenter::with_observability(obs_hub.clone());
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });

    let mut moq_srv = MoqServer::new(
        MoqServerConfig {
            enable: true,
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
    )
    .unwrap()
    .with_observability(obs_hub.clone());
    let moq_port = moq_srv.bind().unwrap();
    let cert_hashes_handle = moq_srv.cert_hashes_handle();
    let initial_hashes = cert_hashes_handle.current_sha256_hashes();
    tokio::spawn(async move {
        let _ = moq_srv.run().await;
    });

    let http_listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_srv = HttpServer::new(
        HttpServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: http_port,
            workers: 1,
        },
        sc_tx.clone(),
        ServiceBus::new(),
    )
    .with_observability(obs_hub.clone())
    .with_protocols_info(ServerProtocolsInfo {
        version: "0.1.0".to_owned(),
        http: ProtocolEndpointInfo {
            enabled: true,
            port: http_port,
        },
        rtmp: Default::default(),
        rtsp: Default::default(),
        webrtc_udp: Default::default(),
        moq: MoqEndpointInfo {
            enabled: true,
            port: moq_port,
            webtransport_path: "/moq".to_owned(),
            cert_sha256_hashes: initial_hashes,
        },
        monitoring: None,
    })
    .with_moq_cert_hashes_getter(Arc::new(move || cert_hashes_handle.current_sha256_hashes()));
    tokio::spawn(async move {
        let _ = http_srv.serve_with_listener(http_listener).await;
    });

    // 1. Verify `/rest/v1/server-info` exposes dynamic self-signed ECDSA P-256 SHA-256 cert fingerprint
    let info = http_get_json(http_port, "/rest/v1/server-info").await;
    assert_eq!(info["moq"]["enabled"], true);
    assert_eq!(info["moq"]["port"], moq_port);
    let cert_hash = info["moq"]["cert_sha256_hashes"][0]
        .as_str()
        .expect("cert hash present")
        .to_owned();
    assert_eq!(cert_hash.len(), 64);

    let moq_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), moq_port);
    let ns = TrackNamespace::from_yams_stream("live", "moq_e2e");

    // 2. Also attach a cross-protocol HTTP-FLV StreamCenter subscriber to verify MoQ Ingest -> StreamCenter bridging!
    // First connect Native QUIC (`ALPN: moqt`) Publisher
    let mut pub_client = timeout(
        Duration::from_secs(5),
        TestQuicMoqClient::connect(moq_addr, ALPN_MOQT, &cert_hash, "/moq/live/moq_e2e"),
    )
    .await
    .expect("Native QUIC publisher handshake timed out");

    // Announce catalog, video, and audio via PUBLISH
    for (req_id, tname, alias) in [(0u64, "catalog", 1u64), (2, "video", 2), (4, "audio", 3)] {
        let (_, reply) = pub_client
            .send_request_and_wait_reply(RequestStreamMessage::Publish(PublishRequest {
                request_id: RequestId(req_id),
                track: FullTrackName::new(ns.clone(), tname),
                track_alias: TrackAlias(alias),
                group_order: GroupOrder::Ascending,
                largest_location: None,
                forward: true,
                parameters: vec![],
            }))
            .await;
        assert!(
            matches!(reply, RequestStreamMessage::PublishOk(_)),
            "expected PublishOk for {tname}, got {reply:?}"
        );
    }

    // Subscribe from StreamCenter as an HTTP-FLV consumer to verify cross-protocol MoQ Ingest -> StreamCenter
    let (flv_tx, flv_rx) = oneshot::channel();
    sc_tx
        .send(StreamCenterEvent::Subscribe {
            stream_id: StreamIdentifier {
                app: "live".to_owned(),
                stream_name: "moq_e2e".to_owned(),
            },
            protocol: PlayProtocol::HTTPFLV,
            endpoint: EndpointInfo::new(Some("flv-bridge-check".to_owned()), None),
            context: HashMap::new(),
            result_sender: flv_tx,
        })
        .unwrap();
    let mut flv_sub = flv_rx.await.unwrap().unwrap();

    // Publish MSF Catalog Snapshot + 2 GOPs of H.264 (Annex-B avc3) + Opus Audio
    let catalog = MsfCatalog {
        version: MSF_CATALOG_VERSION,
        generated_at: Some(1_700_000_000_000),
        is_complete: Some(true),
        tracks: vec![
            MsfTrack {
                namespace: None,
                name: "video".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: None,
                codec: Some(WebCodecsCodec::Avc3 {
                    profile_idc: 0x42,
                    constraint_flags: 0xc0,
                    level_idc: 0x1e,
                }),
                width: Some(64),
                height: Some(64),
                framerate: Some(30.0),
                bitrate: Some(500_000),
                timescale: Some(LOC_MICROSECOND_TIMESCALE),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: vec![],
            },
            MsfTrack {
                namespace: None,
                name: "audio".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Audio),
                is_live: true,
                stream_mapping: None,
                codec: Some(WebCodecsCodec::Opus),
                width: None,
                height: None,
                framerate: None,
                bitrate: Some(64_000),
                timescale: Some(LOC_MICROSECOND_TIMESCALE),
                samplerate: Some(48_000),
                channel_config: Some("2".to_owned()),
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: vec![],
            },
        ],
    };
    let cat_json = Bytes::from(MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap());
    pub_client.send_subgroup_objects(
        TrackAlias(1),
        GroupId(0),
        PublisherPriority(0),
        &[(0, vec![], cat_json)],
        true,
    );

    // GOP 0: KeyFrame + P-frame + Opus packet
    pub_client.send_subgroup_objects(
        TrackAlias(2),
        GroupId(0),
        PublisherPriority(64),
        &[
            (
                0,
                vec![
                    LocProperty::Timestamp(0),
                    LocProperty::VideoFrameMarking(VideoFrameMarking::keyframe()),
                ],
                make_annexb_idr_with_sps_pps(),
            ),
            (
                1,
                vec![
                    LocProperty::Timestamp(33_333),
                    LocProperty::VideoFrameMarking(VideoFrameMarking::delta_frame(true)),
                ],
                make_annexb_p_frame(),
            ),
        ],
        true,
    );
    pub_client.send_subgroup_objects(
        TrackAlias(3),
        GroupId(0),
        PublisherPriority(32),
        &[
            (
                0,
                vec![LocProperty::Timestamp(20_000)],
                Bytes::from_static(b"opus-frame-0"),
            ),
            (
                1,
                vec![LocProperty::Timestamp(40_000)],
                Bytes::from_static(b"opus-frame-1"),
            ),
            (
                2,
                vec![LocProperty::Timestamp(60_000)],
                Bytes::from_static(b"opus-frame-2"),
            ),
        ],
        true,
    );

    // GOP 1: Second KeyFrame + Audio so StreamCenter MixQueue flushes both GOP 0 and GOP 1
    pub_client.send_subgroup_objects(
        TrackAlias(2),
        GroupId(1),
        PublisherPriority(64),
        &[(
            0,
            vec![
                LocProperty::Timestamp(66_666),
                LocProperty::VideoFrameMarking(VideoFrameMarking::keyframe()),
            ],
            make_annexb_idr_with_sps_pps(),
        )],
        false,
    );
    pub_client.send_subgroup_objects(
        TrackAlias(3),
        GroupId(1),
        PublisherPriority(32),
        &[(
            0,
            vec![LocProperty::Timestamp(80_000)],
            Bytes::from_static(b"opus-frame-3"),
        )],
        false,
    );

    for _ in 0..8 {
        pub_client.step_io().await;
    }

    // Verify cross-protocol HTTP-FLV subscriber received VideoConfig + Video + Audio from MoQ publisher!
    let mut got_vcfg = false;
    let mut got_video = 0usize;
    let mut got_audio = 0usize;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (!got_vcfg || got_video < 2 || got_audio < 1) {
        pub_client.step_io().await;
        while let Ok(f) = flv_sub.media_receiver.try_recv() {
            match f {
                MediaFrame::VideoConfig { .. } => got_vcfg = true,
                MediaFrame::Video { .. } => got_video += 1,
                MediaFrame::Audio { .. } => got_audio += 1,
                _ => {}
            }
        }
    }
    assert!(
        got_vcfg,
        "HTTP-FLV subscriber did not receive VideoConfig from MoQ publisher"
    );
    assert!(got_video >= 2, "expected >=2 video frames, got {got_video}");
    assert!(got_audio >= 1, "expected >=1 audio frames, got {got_audio}");

    // 3. Connect a WebTransport over HTTP/3 (`ALPN: h3`) Subscriber on the SAME UDP port!
    let mut sub_wt = timeout(
        Duration::from_secs(5),
        TestQuicMoqClient::connect(moq_addr, ALPN_H3, &cert_hash, "/moq/live/moq_e2e"),
    )
    .await
    .expect("WebTransport subscriber handshake timed out");

    for (req_id, tname) in [(0u64, "catalog"), (2, "video"), (4, "audio")] {
        let (_, reply) = sub_wt
            .send_request_and_wait_reply(RequestStreamMessage::Subscribe(SubscribeRequest {
                request_id: RequestId(req_id),
                track: FullTrackName::new(ns.clone(), tname),
                parameters: vec![],
            }))
            .await;
        assert!(
            matches!(reply, RequestStreamMessage::SubscribeOk(_)),
            "expected SubscribeOk for {tname}, got {reply:?}"
        );
    }

    // Push live P-frame + Audio from publisher so MixQueue flushes and live egress delivers alongside GOP bootstrap
    pub_client.send_subgroup_objects(
        TrackAlias(2),
        GroupId(1),
        PublisherPriority(64),
        &[(
            1,
            vec![
                LocProperty::Timestamp(100_000),
                LocProperty::VideoFrameMarking(VideoFrameMarking::delta_frame(true)),
            ],
            make_annexb_p_frame(),
        )],
        true,
    );
    pub_client.send_subgroup_objects(
        TrackAlias(3),
        GroupId(1),
        PublisherPriority(32),
        &[(
            1,
            vec![LocProperty::Timestamp(100_000)],
            Bytes::from_static(b"opus-frame-4"),
        )],
        true,
    );

    // Flush publisher UDP datagrams and let subscriber ingest the GOP bootstrap + live frames before issuing FETCH
    for _ in 0..8 {
        pub_client.step_io().await;
        sub_wt.step_io().await;
    }

    // Issue a standalone FETCH for video Group 0..=1 over WebTransport
    let (_, fetch_reply) = sub_wt
        .send_request_and_wait_reply(RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId(6),
            subscriber_priority: moq_formats::primitives::SubscriberPriority(128),
            group_order: GroupOrder::Ascending,
            mode: FetchMode::Standalone {
                track: FullTrackName::new(ns.clone(), "video"),
                start: Location {
                    group: GroupId(0),
                    object: ObjectId(0),
                },
                end: Location {
                    group: GroupId(1),
                    object: ObjectId(10),
                },
            },
            parameters: vec![],
        }))
        .await;
    assert!(
        matches!(fetch_reply, RequestStreamMessage::FetchOk(_)),
        "expected FetchOk, got {fetch_reply:?}"
    );

    // Drive both clients briefly to receive Subgroup + Fetch uni streams
    for _ in 0..12 {
        pub_client.step_io().await;
        sub_wt.step_io().await;
    }

    let (subgroups, fetches) = collect_decoded_uni_streams(&sub_wt);
    assert!(
        subgroups.len() >= 2,
        "expected WebTransport subscriber to receive catalog + media Subgroup streams, got {}",
        subgroups.len()
    );
    assert!(
        !fetches.is_empty(),
        "expected WebTransport subscriber to receive FETCH data stream"
    );

    // Verify decoded MSF Catalog snapshot sent by YAMS MoqEgressEngine contains `avc1.*` + initData
    let found_catalog = subgroups.iter().any(|(_, objs)| {
        objs.iter().any(|o| {
            matches!(
                MsfCatalogDocument::from_json_slice(&o.payload),
                Ok(MsfCatalogDocument::Snapshot(cat))
                    if cat.tracks.iter().any(|t| t.name == "video" && t.init_data.is_some())
            )
        })
    });
    assert!(
        found_catalog,
        "WebTransport subscriber did not receive valid MSF Catalog snapshot"
    );

    // 4. Verify Observability REST endpoint reports both `raw_quic` publisher & `webtransport` subscriber `moq_session` nodes!
    let sessions_json = http_get_json(http_port, "/rest/v1/sessions?kind=moq_session").await;
    let items = sessions_json.as_array().expect("sessions array");
    assert!(
        items.len() >= 2,
        "expected >=2 active moq_session observability nodes, got {items:?}"
    );
    assert!(items.iter().any(|n| {
        n["snapshot"]["role"] == "publish"
            && n["snapshot"]["transport"]["underlay"] == "raw_quic"
            && n["snapshot"]["stream_id"] == "live/moq_e2e"
    }));
    assert!(items.iter().any(|n| {
        n["snapshot"]["role"] == "play"
            && n["snapshot"]["transport"]["underlay"] == "webtransport"
            && n["snapshot"]["stream_id"] == "live/moq_e2e"
    }));
}

#[tokio::test]
async fn test_rtmp_ingest_to_moq_egress_cross_protocol_bridge() {
    let mut stream_center = StreamCenter::new();
    let sc_tx = stream_center.get_event_sender();
    tokio::spawn(async move {
        let _ = stream_center.run().await;
    });

    let mut moq_srv = MoqServer::new(
        MoqServerConfig {
            enable: true,
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        sc_tx.clone(),
    )
    .unwrap();
    let moq_port = moq_srv.bind().unwrap();
    let cert_hash = moq_srv.cert_hashes_handle().current_sha256_hashes()[0].clone();
    tokio::spawn(async move {
        let _ = moq_srv.run().await;
    });

    // 1. Publish into StreamCenter simulating an RTMP/WebRTC upstream source
    let stream_id = StreamIdentifier {
        app: "live".to_owned(),
        stream_name: "rtmp_src".to_owned(),
    };
    let (pub_tx, pub_rx) = oneshot::channel();
    sc_tx
        .send(StreamCenterEvent::Publish {
            protocol: PublishProtocol::RTMP,
            stream_id: stream_id.clone(),
            endpoint: EndpointInfo::new(Some("rtmp-pub-1".to_owned()), None),
            track_ids: Box::new(StreamTrackIds::default()),
            context: HashMap::new(),
            result_sender: pub_tx,
        })
        .unwrap();
    let pub_resp = pub_rx.await.unwrap().unwrap();

    let vcfg = make_test_video_config();
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };
    let idr_nal = NalUnit::decode_from_bytes(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let p_nal = NalUnit::decode_from_bytes(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    pub_resp
        .frame_sender
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr_nal],
            },
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(b"rtmp-bridged-audio-0"),
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(33_333_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![p_nal.clone()],
            },
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                40_000_000,
            ),
            payload: Bytes::from_static(b"rtmp-bridged-audio-1"),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(30)).await;

    // 2. Connect MoQ subscriber and verify GOP fast-start + synthesized MSF catalog + live A/V delivery
    let moq_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), moq_port);
    let mut sub = timeout(
        Duration::from_secs(5),
        TestQuicMoqClient::connect(moq_addr, ALPN_MOQT, &cert_hash, "/moq/live/rtmp_src"),
    )
    .await
    .unwrap();

    let ns = TrackNamespace::from_yams_stream("live", "rtmp_src");
    for (req_id, tname) in [(0u64, "catalog"), (2, "video"), (4, "audio")] {
        let (_, reply) = sub
            .send_request_and_wait_reply(RequestStreamMessage::Subscribe(SubscribeRequest {
                request_id: RequestId(req_id),
                track: FullTrackName::new(ns.clone(), tname),
                parameters: vec![],
            }))
            .await;
        assert!(matches!(reply, RequestStreamMessage::SubscribeOk(_)));
    }

    // Emit next live RTMP A/V tick so StreamSource::on_new_consumer flushes GOP cache + live frames
    pub_resp
        .frame_sender
        .send(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(66_666_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![p_nal],
            },
        })
        .await
        .unwrap();
    pub_resp
        .frame_sender
        .send(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                60_000_000,
            ),
            payload: Bytes::from_static(b"rtmp-bridged-audio-2"),
        })
        .await
        .unwrap();

    for _ in 0..10 {
        sub.step_io().await;
    }

    let (subgroups, _) = collect_decoded_uni_streams(&sub);
    assert!(
        subgroups.len() >= 3,
        "expected catalog + video + audio fast-start Subgroup streams from RTMP source, got {}",
        subgroups.len()
    );
}
