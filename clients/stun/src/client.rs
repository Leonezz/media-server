//! Thin single-loop Tokio STUN Client built directly on Sans-I/O [`StunTransactionPool`]
//! with zero-cost [`WireTap`] raw packet & RTT telemetry.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{SinkExt, StreamExt};
use tokio::net::{TcpSocket, UdpSocket};
use tokio_util::{bytes::Bytes, codec::Framed};

use client_utils::{
    dtls::ClientDtlsEndpoint,
    tap::{NoopTap, TapDir, TapEvent, TapHandshakeEvent, WireTap},
    tls::{ClientTlsConfig, RustlsClientStream},
};
use stun_formats::{
    attributes::rfc8489::{ErrorCode, MappedAddress, XorMappedAddress},
    builder::Signing,
    header::{MessageClass, TransactionId},
    message::{Message, MessageFramed},
    methods::StunMethod,
};
use stun_proto::tx_pool::{CompletedStunTx, StunTransactionPool, StunTxConfig, StunTxTimeoutEvent};
use utils::net::protocol::Protocol;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::errors::{StunClientError, StunClientResult};

#[derive(Debug, Clone)]
pub struct StunClient<T: WireTap = NoopTap> {
    protocol: Protocol,
    local_addr: SocketAddr,
    tx_config: StunTxConfig,
    tls: Option<(String, ClientTlsConfig)>,
    tap: Arc<Mutex<T>>,
}

impl StunClient<NoopTap> {
    pub fn new(protocol: Protocol, local_addr: SocketAddr) -> Self {
        Self {
            protocol,
            local_addr,
            tx_config: StunTxConfig::default(),
            tls: None,
            tap: Arc::new(Mutex::new(NoopTap)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StunBindingResult {
    pub mapped_addr: SocketAddr,
    pub rtt: Option<Duration>,
    pub response: Message,
}

/// Extract the reflexive transport address from a STUN Binding response.
pub fn extract_mapped_address(response: &Message) -> StunClientResult<SocketAddr> {
    match response.message_class() {
        MessageClass::SuccessResponse => match response.get_attr::<XorMappedAddress>() {
            Some(Ok(mapped)) => Ok(mapped.0),
            Some(Err(error)) => {
                if let Some(Ok(mapped)) = response.get_attr::<MappedAddress>() {
                    return Ok(mapped.0);
                }
                Err(error).ctx(StunClientError::Message, |e| {
                    frame!("stun.xor_mapped_address").with_reason(e.diagnostic())
                })
            }
            None => response
                .get_attr::<MappedAddress>()
                .ok_or(StunClientError::MissingMappedAddress)?
                .ctx(StunClientError::Message, |e| {
                    frame!("stun.mapped_address").with_reason(e.diagnostic())
                })
                .map(|mapped| mapped.0),
        },
        MessageClass::ErrorResponse => {
            let code = response
                .get_attr::<ErrorCode>()
                .transpose()
                .ctx(StunClientError::Message, |e| {
                    frame!("stun.error_code").with_reason(e.diagnostic())
                })?
                .map_or(0, |e| e.code);
            Err(StunClientError::Rejected { code })
        }
        _ => Err(StunClientError::UnexpectedResponse),
    }
}

impl<T: WireTap> StunClient<T> {
    pub fn with_tx_config(mut self, tx_config: StunTxConfig) -> Self {
        self.tx_config = tx_config;
        self
    }

    pub fn with_tls(mut self, server_name: impl Into<String>, tls: ClientTlsConfig) -> Self {
        self.tls = Some((server_name.into(), tls));
        self
    }

    pub fn with_tap<U: WireTap>(self, tap: U) -> StunClient<U> {
        StunClient {
            protocol: self.protocol,
            local_addr: self.local_addr,
            tx_config: self.tx_config,
            tls: self.tls,
            tap: Arc::new(Mutex::new(tap)),
        }
    }

    pub fn with_shared_tap<U: WireTap>(self, tap: Arc<Mutex<U>>) -> StunClient<U> {
        StunClient {
            protocol: self.protocol,
            local_addr: self.local_addr,
            tx_config: self.tx_config,
            tls: self.tls,
            tap,
        }
    }

    /// Execute a single STUN request-response transaction against `server_addr`.
    pub async fn request(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        match self.protocol {
            Protocol::Udp => self.request_udp(server_addr, request).await,
            Protocol::Tcp => self.request_tcp(server_addr, request).await,
        }
    }

    /// Issue a RFC 8489 Binding request and extract the mapped reflexive address.
    pub async fn binding_request(
        &self,
        server_addr: SocketAddr,
    ) -> StunClientResult<StunBindingResult> {
        let request = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())?;
        let completed = self.request(server_addr, request).await?;
        let mapped_addr = extract_mapped_address(&completed.response)?;
        Ok(StunBindingResult {
            mapped_addr,
            rtt: completed.rtt,
            response: completed.response,
        })
    }

    fn emit_handshake_tap(&self, now: Instant, event: TapHandshakeEvent) {
        if T::ENABLED
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(now, TapEvent::Handshake(event));
        }
    }

    async fn request_udp(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        if let Some((server_name, tls_cfg)) = &self.tls {
            return self
                .request_dtls_udp(server_addr, request, server_name, tls_cfg)
                .await;
        }
        if !self.tx_config.is_representable(false) {
            return Err(StunClientError::InvalidTimeout);
        }
        let socket = UdpSocket::bind(self.local_addr)
            .await
            .ctx(StunClientError::Io, |e| {
                frame!("stun.udp.bind", port = self.local_addr.port()).with_reason(e.diagnostic())
            })?;
        let tx_id = *request.transaction_id();
        let raw = Bytes::from(request.encode()?);

        let mut pool = StunTransactionPool::new(self.tx_config);
        let t0 = Instant::now();
        let initial = pool.start_request(t0, tx_id, server_addr, raw, false, ());
        socket
            .send_to(&initial.bytes, initial.dst)
            .await
            .ctx(StunClientError::Io, |e| {
                frame!("stun.udp.send", bytes = initial.bytes.len()).with_reason(e.diagnostic())
            })?;
        self.emit_handshake_tap(
            t0,
            TapHandshakeEvent::StunTransaction {
                tx_id: *tx_id.as_bytes(),
                direction: TapDir::Tx,
                peer_addr: initial.dst,
                is_retransmit: false,
                rtt: None,
                raw: initial.bytes,
            },
        );

        let mut recv_buf = vec![0u8; 4096];
        loop {
            let next_deadline = pool
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));

            tokio::select! {
                recv = socket.recv_from(&mut recv_buf) => {
                    let (n, src_addr) = recv.ctx(StunClientError::Io, |e| frame!("stun.udp.receive").with_reason(e.diagnostic()))?;
                    let now = Instant::now();
                    let pkt_slice = &recv_buf[..n];
                    if let Ok(msg) = Message::decode(pkt_slice)
                        && let Some(done) = pool.on_response(now, src_addr, msg)
                    {
                        if T::ENABLED {
                            self.emit_handshake_tap(
                                now,
                                TapHandshakeEvent::StunTransaction {
                                    tx_id: *done.tx_id.as_bytes(),
                                    direction: TapDir::Rx,
                                    peer_addr: src_addr,
                                    is_retransmit: false,
                                    rtt: done.rtt,
                                    raw: Bytes::copy_from_slice(pkt_slice),
                                },
                            );
                        }
                        return Ok(done);
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    for ev in pool.handle_timeout(now) {
                        match ev {
                            StunTxTimeoutEvent::Retransmit(transmit) => {
                                socket.send_to(&transmit.bytes, transmit.dst).await
                                    .ctx(StunClientError::Io, |e| frame!("stun.udp.retransmit", bytes = transmit.bytes.len()).with_reason(e.diagnostic()))?;
                                self.emit_handshake_tap(
                                    now,
                                    TapHandshakeEvent::StunTransaction {
                                        tx_id: *transmit.tx_id.as_bytes(),
                                        direction: TapDir::Tx,
                                        peer_addr: transmit.dst,
                                        is_retransmit: true,
                                        rtt: None,
                                        raw: transmit.bytes,
                                    },
                                );
                            }
                            StunTxTimeoutEvent::TimedOut { .. } => {
                                return Err(StunClientError::Exhausted {transmissions: self.tx_config.max_transmissions.max(1)});
                            }
                        }
                    }
                }
            }
        }
    }

    async fn request_dtls_udp(
        &self,
        server_addr: SocketAddr,
        request: Message,
        server_name: &str,
        tls_cfg: &ClientTlsConfig,
    ) -> StunClientResult<CompletedStunTx<()>> {
        if !self.tx_config.is_representable(false) {
            return Err(StunClientError::InvalidTimeout);
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(self.tx_config.reliable_timeout)
            .ok_or(StunClientError::InvalidTimeout)?;
        let socket = UdpSocket::bind(self.local_addr)
            .await
            .ctx(StunClientError::Io, |e| {
                frame!("stun.dtls.bind", port = self.local_addr.port()).with_reason(e.diagnostic())
            })?;
        socket
            .connect(server_addr)
            .await
            .ctx(StunClientError::Io, |e| {
                frame!("stun.dtls.connect").with_reason(e.diagnostic())
            })?;
        let mut dtls = ClientDtlsEndpoint::new(server_name, tls_cfg, Instant::now())?;
        let mut tap = self.tap.clone();
        let mut recv_buf = vec![0u8; 4096];

        // Complete DTLS handshake under reliable_timeout before sending STUN request.
        let init = dtls.handle_timeout(Instant::now(), &mut tap)?;
        for pkt in init.packets_to_send {
            socket.send(&pkt).await.ctx(StunClientError::Io, |e| {
                frame!("stun.dtls.handshake_send").with_reason(e.diagnostic())
            })?;
        }
        while !dtls.is_connected() {
            let step_deadline = dtls
                .next_timeout()
                .map(|d| tokio::time::Instant::from_std(d).min(deadline))
                .unwrap_or(deadline);
            tokio::select! {
                _ = tokio::time::sleep_until(step_deadline) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(StunClientError::Exhausted { transmissions: 1 });
                    }
                    let out = dtls.handle_timeout(Instant::now(), &mut tap)?;
                    for pkt in out.packets_to_send {
                        socket.send(&pkt).await.ctx(StunClientError::Io, |e| {
                            frame!("stun.dtls.handshake_retry").with_reason(e.diagnostic())
                        })?;
                    }
                    if out.closed {
                        return Err(StunClientError::Closed);
                    }
                }
                recv = socket.recv(&mut recv_buf) => {
                    let n = recv.ctx(StunClientError::Io, |e| {
                        frame!("stun.dtls.handshake_recv").with_reason(e.diagnostic())
                    })?;
                    let out = dtls.handle_packet(Instant::now(), &recv_buf[..n], &mut tap)?;
                    for pkt in out.packets_to_send {
                        socket.send(&pkt).await.ctx(StunClientError::Io, |e| {
                            frame!("stun.dtls.handshake_send").with_reason(e.diagnostic())
                        })?;
                    }
                    if out.closed {
                        return Err(StunClientError::Closed);
                    }
                }
            }
        }

        let tx_id = *request.transaction_id();
        let raw = Bytes::from(request.encode()?);
        let mut pool = StunTransactionPool::new(self.tx_config);
        let t0 = Instant::now();
        let initial = pool.start_request(t0, tx_id, server_addr, raw, false, ());
        for pkt in dtls.send_app_data(t0, &initial.bytes, &mut tap)? {
            socket.send(&pkt).await.ctx(StunClientError::Io, |e| {
                frame!("stun.dtls.send").with_reason(e.diagnostic())
            })?;
        }
        self.emit_handshake_tap(
            t0,
            TapHandshakeEvent::StunTransaction {
                tx_id: *tx_id.as_bytes(),
                direction: TapDir::Tx,
                peer_addr: initial.dst,
                is_retransmit: false,
                rtt: None,
                raw: initial.bytes,
            },
        );

        loop {
            let next_deadline = pool
                .next_timeout()
                .unwrap_or_else(|| Instant::now() + Duration::from_secs(1));
            tokio::select! {
                recv = socket.recv(&mut recv_buf) => {
                    let n = recv.ctx(StunClientError::Io, |e| {
                        frame!("stun.dtls.receive").with_reason(e.diagnostic())
                    })?;
                    let now = Instant::now();
                    let out = dtls.handle_packet(now, &recv_buf[..n], &mut tap)?;
                    for pkt in out.packets_to_send {
                        let _ = socket.send(&pkt).await;
                    }
                    for app_pkt in out.app_packets {
                        if let Ok(msg) = Message::decode(&app_pkt)
                            && let Some(done) = pool.on_response(now, server_addr, msg)
                        {
                            if T::ENABLED {
                                self.emit_handshake_tap(
                                    now,
                                    TapHandshakeEvent::StunTransaction {
                                        tx_id: *done.tx_id.as_bytes(),
                                        direction: TapDir::Rx,
                                        peer_addr: server_addr,
                                        is_retransmit: false,
                                        rtt: done.rtt,
                                        raw: Bytes::copy_from_slice(&app_pkt),
                                    },
                                );
                            }
                            for pkt in dtls.close_notify(now, &mut tap).unwrap_or_default() {
                                let _ = socket.send(&pkt).await;
                            }
                            return Ok(done);
                        }
                    }
                    if out.closed {
                        return Err(StunClientError::Closed);
                    }
                }
                _ = tokio::time::sleep_until(next_deadline.into()) => {
                    let now = Instant::now();
                    for ev in pool.handle_timeout(now) {
                        match ev {
                            StunTxTimeoutEvent::Retransmit(transmit) => {
                                for pkt in dtls.send_app_data(now, &transmit.bytes, &mut tap)? {
                                    socket.send(&pkt).await.ctx(StunClientError::Io, |e| {
                                        frame!("stun.dtls.retransmit").with_reason(e.diagnostic())
                                    })?;
                                }
                                self.emit_handshake_tap(
                                    now,
                                    TapHandshakeEvent::StunTransaction {
                                        tx_id: *transmit.tx_id.as_bytes(),
                                        direction: TapDir::Tx,
                                        peer_addr: transmit.dst,
                                        is_retransmit: true,
                                        rtt: None,
                                        raw: transmit.bytes,
                                    },
                                );
                            }
                            StunTxTimeoutEvent::TimedOut { .. } => {
                                return Err(StunClientError::Exhausted {
                                    transmissions: self.tx_config.max_transmissions.max(1),
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    async fn request_tcp(
        &self,
        server_addr: SocketAddr,
        request: Message,
    ) -> StunClientResult<CompletedStunTx<()>> {
        if !self.tx_config.is_representable(true) {
            return Err(StunClientError::InvalidTimeout);
        }
        let connect_t0 = Instant::now();
        let deadline = tokio::time::Instant::now()
            .checked_add(self.tx_config.reliable_timeout)
            .ok_or(StunClientError::InvalidTimeout)?;
        let tcp_socket = if self.local_addr.is_ipv4() {
            TcpSocket::new_v4()?
        } else {
            TcpSocket::new_v6()?
        };
        tcp_socket.set_reuseaddr(true)?;
        if self.local_addr.port() != 0 || !self.local_addr.ip().is_unspecified() {
            tcp_socket
                .bind(self.local_addr)
                .ctx(StunClientError::Io, |e| {
                    frame!("stun.tcp.bind", port = self.local_addr.port())
                        .with_reason(e.diagnostic())
                })?;
        }
        let stream = tokio::time::timeout_at(deadline, tcp_socket.connect(server_addr))
            .await
            .ctx(StunClientError::Timeout, |_| frame!("stun.tcp.connect"))?
            .ctx(StunClientError::Io, |e| {
                frame!("stun.tcp.connect").with_reason(e.diagnostic())
            })?;
        if let Err(error) = stream.set_nodelay(true) {
            log_failure!(
                DEBUG,
                "stun.tcp.nodelay",
                &error,
                error.diagnostic_or("io.failure"),
                "STUN connection continuing with default Nagle setting"
            );
        }
        if T::ENABLED {
            let local_addr = stream.local_addr()?;
            let connect_dur = connect_t0.elapsed();
            self.emit_handshake_tap(
                Instant::now(),
                TapHandshakeEvent::TcpConnected {
                    local_addr,
                    peer_addr: server_addr,
                    duration: connect_dur,
                },
            );
        }
        if let Some((server_name, tls_cfg)) = &self.tls {
            let rustls_cfg = tls_cfg.build_rustls_config()?;
            let mut tap = self.tap.clone();
            let tls_stream = tokio::time::timeout_at(
                deadline,
                RustlsClientStream::connect_with_tap(stream, server_name, rustls_cfg, &mut tap),
            )
            .await
            .ctx(StunClientError::Timeout, |_| frame!("stuns.tls.connect"))??;
            return self
                .drive_framed_request(
                    Framed::new(tls_stream, MessageFramed),
                    server_addr,
                    request,
                    deadline,
                )
                .await;
        }
        self.drive_framed_request(
            Framed::new(stream, MessageFramed),
            server_addr,
            request,
            deadline,
        )
        .await
    }

    async fn drive_framed_request<IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        &self,
        mut framed: Framed<IO, MessageFramed>,
        server_addr: SocketAddr,
        request: Message,
        deadline: tokio::time::Instant,
    ) -> StunClientResult<CompletedStunTx<()>> {
        let tx_id = *request.transaction_id();
        let raw = Bytes::from(request.encode()?);
        let mut pool = StunTransactionPool::new(self.tx_config);
        let t_send = Instant::now();
        let initial = pool.start_request(t_send, tx_id, server_addr, raw, true, ());
        tokio::time::timeout_at(deadline, framed.send(request))
            .await
            .ctx(StunClientError::Timeout, |_| frame!("stun.tcp.send"))?
            .ctx(StunClientError::Message, |e| {
                frame!("stun.tcp.send").with_reason(e.diagnostic())
            })?;
        self.emit_handshake_tap(
            t_send,
            TapHandshakeEvent::StunTransaction {
                tx_id: *tx_id.as_bytes(),
                direction: TapDir::Tx,
                peer_addr: server_addr,
                is_retransmit: false,
                rtt: None,
                raw: initial.bytes,
            },
        );

        loop {
            let msg = tokio::time::timeout_at(deadline, framed.next())
                .await
                .ctx(StunClientError::Timeout, |_| frame!("stun.tcp.receive"))?
                .ok_or(StunClientError::Closed)?
                .ctx(StunClientError::Message, |e| {
                    frame!("stun.tcp.receive").with_reason(e.diagnostic())
                })?;
            let now = Instant::now();
            if let Some(done) = pool.on_response(now, server_addr, msg) {
                if T::ENABLED {
                    match done.response.encode() {
                        Ok(raw) => self.emit_handshake_tap(
                            now,
                            TapHandshakeEvent::StunTransaction {
                                tx_id: *done.tx_id.as_bytes(),
                                direction: TapDir::Rx,
                                peer_addr: server_addr,
                                is_retransmit: false,
                                rtt: done.rtt,
                                raw: Bytes::from(raw),
                            },
                        ),
                        Err(error) => log_failure!(
                            WARN,
                            "stun.tap",
                            &error,
                            error.diagnostic_or("stun.message"),
                            "Could not record the STUN response"
                        ),
                    }
                }
                return Ok(done);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::MemoryTap;
    use stun_formats::{
        attributes::rfc8489::XorMappedAddress, builder::Signing, header::TransactionId,
        methods::StunMethod,
    };

    #[tokio::test]
    async fn tcp_eof_is_not_a_response_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = StunClient::new(Protocol::Tcp, "127.0.0.1:0".parse().unwrap());
        let req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap();
        let (result, ()) = tokio::join!(client.request(addr, req), async {
            let (socket, _) = listener.accept().await.unwrap();
            Framed::new(socket, MessageFramed)
                .next()
                .await
                .unwrap()
                .unwrap();
        });
        assert!(matches!(result, Err(StunClientError::Closed)));
    }

    #[tokio::test]
    async fn test_stun_client_udp_retransmit_and_wire_tap() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            // Drop first packet to trigger 1 RTO retransmission!
            let (_n1, _peer1) = server_sock.recv_from(&mut buf).await.unwrap();
            let (n2, peer2) = server_sock.recv_from(&mut buf).await.unwrap();
            let req = Message::decode(&buf[..n2]).unwrap();
            let resp = Message::success_response(&req)
                .attr(&XorMappedAddress(peer2))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&resp, peer2).await.unwrap();
        });

        let tap = MemoryTap::new();
        let client = StunClient::new(Protocol::Udp, "127.0.0.1:0".parse().unwrap())
            .with_tx_config(StunTxConfig {
                initial_rto: Duration::from_millis(40),
                max_transmissions: 3,
                rm_multiplier: 2,
                reliable_timeout: Duration::from_secs(1),
            })
            .with_tap(tap.clone());

        let req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::fingerprint())
            .unwrap();
        let done = client.request(server_addr, req).await.unwrap();
        // Karn's algorithm: 2 transmissions -> rtt is None
        assert_eq!(done.transmissions, 2);
        assert!(done.rtt.is_none());

        server_task.await.unwrap();

        let events = tap.snapshot();
        // Expect 1 initial Tx + 1 retransmit Tx + 1 Rx = 3 STUN tap events
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[1].1,
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                direction: TapDir::Tx,
                is_retransmit: true,
                ..
            })
        ));
        assert!(matches!(
            &events[2].1,
            TapEvent::Handshake(TapHandshakeEvent::StunTransaction {
                direction: TapDir::Rx,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn unrepresentable_timeouts_fail_before_binding_sockets() {
        let occupied_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let occupied_tcp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer: SocketAddr = "127.0.0.1:3478".parse().unwrap();

        for cfg in [
            StunTxConfig {
                initial_rto: Duration::ZERO,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_millis(500),
                max_transmissions: 1,
                rm_multiplier: 0,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::MAX,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_secs(250_000_000),
                max_transmissions: 7,
                rm_multiplier: 16,
                ..Default::default()
            },
            StunTxConfig {
                initial_rto: Duration::from_secs(9_000_000),
                max_transmissions: u32::MAX,
                rm_multiplier: 16,
                ..Default::default()
            },
        ] {
            let err = StunClient::new(Protocol::Udp, occupied_udp.local_addr().unwrap())
                .with_tx_config(cfg)
                .binding_request(peer)
                .await
                .unwrap_err();
            assert!(matches!(err, StunClientError::InvalidTimeout), "{err:?}");
        }

        for bad_reliable in [Duration::ZERO, Duration::MAX] {
            let err = StunClient::new(Protocol::Tcp, occupied_tcp.local_addr().unwrap())
                .with_tx_config(StunTxConfig {
                    reliable_timeout: bad_reliable,
                    ..Default::default()
                })
                .binding_request(peer)
                .await
                .unwrap_err();
            assert!(matches!(err, StunClientError::InvalidTimeout), "{err:?}");
        }
    }

    #[test]
    fn extract_mapped_address_handles_xor_legacy_errors_and_invalid_class() {
        let req = Message::request(StunMethod::BINDING, TransactionId::new_random())
            .finish(Signing::default())
            .unwrap();
        let addr: SocketAddr = "203.0.113.7:4321".parse().unwrap();

        let xor = Message::success_response(&req)
            .attr(&XorMappedAddress(addr))
            .unwrap()
            .finish(Signing::default())
            .unwrap();
        assert_eq!(extract_mapped_address(&xor).unwrap(), addr);

        let legacy = Message::success_response(&req)
            .attr(&MappedAddress(addr))
            .unwrap()
            .finish(Signing::default())
            .unwrap();
        assert_eq!(extract_mapped_address(&legacy).unwrap(), addr);

        let missing = Message::success_response(&req)
            .finish(Signing::default())
            .unwrap();
        assert!(matches!(
            extract_mapped_address(&missing),
            Err(StunClientError::MissingMappedAddress)
        ));

        let rejected = Message::error_response(&req)
            .attr(&ErrorCode::new(401))
            .unwrap()
            .finish(Signing::default())
            .unwrap();
        assert!(matches!(
            extract_mapped_address(&rejected),
            Err(StunClientError::Rejected { code: 401 })
        ));

        assert!(matches!(
            extract_mapped_address(&req),
            Err(StunClientError::UnexpectedResponse)
        ));
    }

    #[tokio::test]
    async fn binding_request_returns_mapped_address_over_udp() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let mapped: SocketAddr = "198.51.100.42:5555".parse().unwrap();

        let server = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let (n, peer) = server_sock.recv_from(&mut buf).await.unwrap();
            let req = Message::decode(&buf[..n]).unwrap();
            assert_eq!(req.message_method(), StunMethod::BINDING);
            let resp = Message::success_response(&req)
                .attr(&XorMappedAddress(mapped))
                .unwrap()
                .finish(Signing::fingerprint())
                .unwrap()
                .encode()
                .unwrap();
            server_sock.send_to(&resp, peer).await.unwrap();
        });

        let client = StunClient::new(Protocol::Udp, "127.0.0.1:0".parse().unwrap());
        let res = client.binding_request(server_addr).await.unwrap();
        assert_eq!(res.mapped_addr, mapped);
        assert!(res.rtt.is_some());
        server.await.unwrap();
    }
}
