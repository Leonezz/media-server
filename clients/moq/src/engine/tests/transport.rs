//! Drive the client against a raw QUIC peer so a test can withhold individual
//! packets, negotiate a REQUEST_UPDATE limit, or stop a partially received stream.
use moq_formats::transport::{
    messages::{ControlStreamMessage, SetupMessage},
    params::SetupOption,
};
use moq_quinn_proto::{Connection, Dir, ReadError, StreamId, VarInt};
use wire_codec::WireEncode;

use super::*;

pub(super) struct QuicLink {
    pub(super) now: Instant,
    pub(super) client: MoqClientEngine<MemoryTap>,
    endpoint: Endpoint,
    handle: ConnectionHandle,
    pub(super) peer: Connection,
    pub(super) video_stream: Option<StreamId>,
}

impl QuicLink {
    pub(super) async fn before_setup_mode(mode: MoqSessionMode) -> Self {
        Self::connect(mode, false, None).await
    }

    pub(super) async fn blocked_publisher() -> Self {
        Self::connect(
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishTracks,
                started_at: SystemTime::UNIX_EPOCH,
            },
            true,
            None,
        )
        .await
    }

    pub(super) async fn connect(
        mode: MoqSessionMode,
        block_uni: bool,
        auth: Option<AuthToken>,
    ) -> Self {
        let srv_cfg_raw = MoqServerConfig::default();
        let (mut quic_server_cfg, cert_resolver) =
            build_quic_server_config(&srv_cfg_raw).await.unwrap();
        let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();
        let quic_client_cfg = build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::PinnedSha256Hex(pinned_hashes),
            Duration::from_secs(30),
            None,
        )
        .unwrap();
        if block_uni {
            let mut quic = moq_quinn_proto::TransportConfig::default();
            // Reserve the single control stream while blocking media streams.
            quic.max_concurrent_uni_streams(VarInt::from_u32(1));
            quic_server_cfg.transport_config(Arc::new(quic));
        }
        let mut endpoint = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(quic_server_cfg)),
            true,
        );
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51020);
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
        let now = Instant::now();
        let mut client = MoqClientEngine::connect(
            now,
            quic_client_cfg,
            MoqClientEngineParams {
                local_addr: local,
                remote_addr: remote,
                server_name: "localhost".to_owned(),
                authority: "localhost:4443".to_owned(),
                transport_path: "/moq".to_owned(),
                namespace: TrackNamespace::from_yams_stream("live", "drain_test"),
                mode,
                auth,
                moqt_cfg: MoqtEngineConfig::default(),
            },
            MemoryTap::new(),
        )
        .unwrap();
        let mut buf = Vec::new();
        let (_, size) = client.poll_transmit(now, &mut buf).unwrap();
        let initial = BytesMut::from(&buf[..size]);
        buf.clear();
        let Some(DatagramEvent::NewConnection(incoming)) =
            endpoint.handle(now, local, Some(remote.ip()), None, initial, &mut buf)
        else {
            panic!("expected a QUIC Initial");
        };
        let (handle, peer) = endpoint.accept(incoming, now, &mut buf, None).unwrap();
        let mut link = Self {
            now,
            client,
            endpoint,
            handle,
            peer,
            video_stream: None,
        };
        link.exchange();
        assert!(!link.client.is_setup_completed());
        assert_eq!(
            link.client.setup_progress(),
            MoqSetupProgress::TransportReady
        );
        link
    }

    pub(super) async fn before_setup(mode: MoqPublishMode) -> Self {
        Self::before_setup_mode(MoqSessionMode::Push {
            publish_mode: mode,
            started_at: SystemTime::UNIX_EPOCH,
        })
        .await
    }

    pub(super) fn complete_setup(&mut self) {
        self.setup_with_options(Vec::new());
    }

    pub(super) fn setup_with_options(&mut self, options: Vec<SetupOption>) {
        // SETUP owns one long-lived unidirectional stream in each direction.
        self.peer.streams().accept(Dir::Uni).unwrap();
        let control = self.peer.streams().open(Dir::Uni).unwrap();
        let setup = ControlStreamMessage::Setup(SetupMessage { options });
        self.write(control, setup.encode_to_bytes().unwrap());
        self.exchange();
        assert!(self.client.is_setup_completed());
    }

    pub(super) fn write(&mut self, id: StreamId, bytes: Bytes) {
        assert_eq!(
            self.peer.send_stream(id).write(&bytes).unwrap(),
            bytes.len()
        );
    }

    pub(super) fn deliver(&mut self, packet: BytesMut) {
        let Some(DatagramEvent::ConnectionEvent(handle, event)) = self.endpoint.handle(
            self.now,
            self.client.local_addr,
            Some(self.client.remote_addr.ip()),
            None,
            packet,
            &mut Vec::new(),
        ) else {
            panic!("established QUIC connection must receive the packet");
        };
        assert_eq!(handle, self.handle);
        self.peer.handle_event(event);
    }

    pub(super) fn send_to_client(&mut self) -> bool {
        while let Some(event) = self.peer.poll_endpoint_events() {
            if let Some(reply) = self.endpoint.handle_event(self.handle, event) {
                self.peer.handle_event(reply);
            }
        }
        let mut sent = false;
        let mut buf = Vec::new();
        while let Some(tx) = self.peer.poll_transmit(self.now, 1, &mut buf) {
            self.client.handle_datagram(
                self.now,
                self.client.remote_addr,
                BytesMut::from(&buf[..tx.size]),
            );
            buf.clear();
            sent = true;
        }
        sent
    }

    pub(super) fn exchange(&mut self) {
        let mut buf = Vec::new();
        for _ in 0..32 {
            while let Some((_, size)) = self.client.poll_transmit(self.now, &mut buf) {
                self.deliver(BytesMut::from(&buf[..size]));
            }
            if !self.send_to_client() {
                return;
            }
        }
        panic!("the in-memory QUIC link did not quiesce");
    }

    pub(super) fn received(&mut self, id: StreamId) -> Bytes {
        let mut bytes = BytesMut::new();
        let mut stream = self.peer.recv_stream(id);
        let mut chunks = stream.read(true).unwrap();
        loop {
            match chunks.next(usize::MAX) {
                Ok(Some(chunk)) => bytes.extend_from_slice(&chunk.bytes),
                Ok(None) => break,
                Err(ReadError::Blocked) if id.dir() == Dir::Bi => break,
                Err(ReadError::Blocked) => panic!("missing FIN on media stream {id}"),
                Err(err) => panic!("unexpected read error on {id}: {err:?}"),
            }
        }
        let _ = chunks.finalize();
        bytes.freeze()
    }

    pub(super) fn grant_uni_credit(&mut self) {
        self.peer
            .set_max_concurrent_streams(Dir::Uni, VarInt::from_u32(20));
        for _ in 0..15 {
            self.now += Duration::from_millis(30);
            self.peer.handle_timeout(self.now);
            self.client.handle_timeout(self.now);
            self.exchange();
            if self.client.is_push_drain_complete() {
                return;
            }
        }
        panic!(
            "did not drain after MAX_STREAMS: {:?}",
            self.client.poll_events()
        );
    }
}
