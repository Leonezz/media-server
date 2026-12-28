//! One owner for the socket, engine, datagram buffers and terminal close.
//! Each operation runs its own protocol loop and returns to the same owner.
mod fetch;
mod publish;
mod subscribe;

use std::{
    future::pending,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Instant,
};

use client_utils::tap::WireTap;
use moq_formats::primitives::{ALPN_H3, ALPN_MOQT};
use moq_proto::{
    moqt_engine::MoqtEngineConfig, tls::build_quic_client_config, underlay_engine::MoqUnderlayKind,
};
use tokio::{
    net::{UdpSocket, lookup_host},
    time,
};
use tokio_util::bytes::BytesMut;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use super::{MoqClient, MoqClientConfig, MoqSessionReport};
use crate::{
    engine::{MoqClientEngine, MoqClientEngineParams, MoqSessionMode},
    errors::{MoqClientError, MoqClientResult, TimeoutStage},
    url::MoqTargetUrl,
};

const DATAGRAM_CAPACITY: usize = 1 << 16;

pub(super) struct Session<'a, T: WireTap> {
    config: &'a MoqClientConfig,
    setup_deadline: Instant,
    // Box the Sans-I/O engine so moving Session across async boundaries does not
    // bloat caller stacks in debug builds.
    engine: Box<MoqClientEngine<Arc<Mutex<T>>>>,
    udp: UdpSocket,
    rx: Vec<u8>,
    tx: Vec<u8>,
    bytes_received: u64,
    bytes_sent: u64,
}

impl<T: WireTap> MoqClient<T> {
    pub(super) async fn bind_and_connect(
        &self,
        target: MoqTargetUrl,
        mode: MoqSessionMode,
        setup_deadline: Instant,
    ) -> MoqClientResult<Session<'_, T>> {
        mode.validate(&target.namespace, self.config.auth.as_ref())?;
        let resolved_underlay = self.config.underlay.resolve(target.default_underlay);
        let alpns = match resolved_underlay {
            MoqUnderlayKind::RawQuic => vec![ALPN_MOQT.to_vec()],
            MoqUnderlayKind::WebTransport => vec![ALPN_H3.to_vec()],
        };

        let quic_cfg = build_quic_client_config(
            &alpns,
            self.config.cert_verification.resolve()?,
            if matches!(mode, MoqSessionMode::Push { .. }) {
                // QUIC transport parameters cover the handshake too. The
                // publication drain below owns the shorter media idle limit.
                self.config.idle_timeout.max(self.config.setup_timeout)
            } else {
                self.config.idle_timeout
            },
            self.config.keep_alive_interval,
        )?;

        let resolved: Vec<SocketAddr> = lookup_host(target.socket_lookup_target())
            .await
            .ctx(MoqClientError::DnsResolution, |error| {
                frame!("moq.dns.resolve", port = target.port).with_reason(error.diagnostic())
            })?
            .collect();
        if resolved.is_empty() {
            return Err(MoqClientError::NoAddresses);
        }

        let remote_addr = match self.config.bind_address {
            Some(bind) => resolved
                .iter()
                .copied()
                .find(|a| a.is_ipv4() == bind.is_ipv4())
                .unwrap_or(resolved[0]),
            None => resolved[0],
        };

        let bind_addr = self.config.bind_address.unwrap_or_else(|| {
            if remote_addr.is_ipv4() {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
            } else {
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
            }
        });

        let udp = UdpSocket::bind(bind_addr)
            .await
            .ctx(MoqClientError::Socket, |error| {
                frame!(
                    "moq.udp.bind",
                    ipv6 = bind_addr.is_ipv6(),
                    port = bind_addr.port()
                )
                .with_reason(error.diagnostic())
            })?;
        let local_addr = udp.local_addr().ctx(MoqClientError::Socket, |error| {
            frame!("moq.udp.local_address").with_reason(error.diagnostic())
        })?;

        let server_name = self
            .config
            .sni_server_name_override
            .clone()
            .unwrap_or_else(|| target.host.clone());
        let engine = MoqClientEngine::connect(
            clock_now(),
            quic_cfg,
            MoqClientEngineParams {
                local_addr,
                remote_addr,
                server_name,
                authority: target.authority,
                transport_path: target.transport_path,
                namespace: target.namespace,
                mode,
                auth: self.config.auth.clone(),
                moqt_cfg: MoqtEngineConfig {
                    setup_timeout: self.config.setup_timeout,
                    max_pending_video_groups: self.config.max_pending_video_groups,
                    server_implementation: format!("yams-moq-client/{}", env!("CARGO_PKG_VERSION")),
                    ..Default::default()
                },
            },
            self.tap.clone(),
        )?;

        Ok(Session {
            engine: Box::new(engine),
            udp,
            tx: Vec::with_capacity(DATAGRAM_CAPACITY),
            rx: vec![0; DATAGRAM_CAPACITY],
            config: &self.config,
            setup_deadline,
            bytes_received: 0,
            bytes_sent: 0,
        })
    }
}

impl<T: WireTap> Session<'_, T> {
    /// The operation deadline starts before DNS. A late wake can also land
    /// past MOQT's later SETUP timer. Settle the earlier deadline before
    /// advancing either protocol or accepting a late handshake datagram.
    fn check_setup(&self, now: Instant) -> MoqClientResult<()> {
        if now >= self.setup_deadline
            && let Some(mode) = self.engine.pending_setup()
        {
            return Err(MoqClientError::Timeout(mode.setup_stage()));
        }
        Ok(())
    }

    fn handle_timeout(&mut self) -> MoqClientResult<()> {
        let now = clock_now();
        self.check_setup(now)?;
        self.engine.handle_timeout(now);
        Ok(())
    }

    /// Receive a bounded batch. No await after consuming the first datagram.
    async fn receive(&mut self) -> MoqClientResult<()> {
        let mut packet = self
            .udp
            .recv_from(&mut self.rx)
            .await
            .ctx(MoqClientError::Socket, |error| {
                frame!("moq.udp.receive", received = 0).with_reason(error.diagnostic())
            })?;
        for i in 0..32 {
            let (len, from) = packet;
            self.bytes_received = self.bytes_received.saturating_add(len as u64);
            let now = clock_now();
            self.check_setup(now)?;
            self.engine
                .handle_datagram(now, from, BytesMut::from(&self.rx[..len]));
            if i == 31 {
                break;
            }
            packet = match self.udp.try_recv_from(&mut self.rx) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                result => result.ctx(MoqClientError::Socket, |error| {
                    frame!("moq.udp.receive", received = i + 1).with_reason(error.diagnostic())
                })?,
            };
        }
        Ok(())
    }

    async fn flush(&mut self) -> MoqClientResult<Option<Instant>> {
        self.check_setup(clock_now())?;
        let Some(mode) = self.engine.pending_setup() else {
            return self.flush_datagrams().await;
        };
        let stage = mode.setup_stage();
        let deadline = self.setup_deadline;
        let next = time::timeout_at(time::Instant::from_std(deadline), self.flush_datagrams())
            .await
            .map_err(|_| MoqClientError::Timeout(stage))??;
        self.check_setup(clock_now())?;
        Ok(Some(next.map_or(deadline, |d| d.min(deadline))))
    }

    async fn flush_datagrams(&mut self) -> MoqClientResult<Option<Instant>> {
        for _ in 0..64 {
            let Some((dst, size)) = self.engine.poll_transmit(clock_now(), &mut self.tx) else {
                return Ok(self.engine.next_timeout(clock_now()));
            };
            let packet = &self.tx[..size];
            let sent = match self.udp.try_send_to(packet, dst) {
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    self.config
                        .session
                        .until_cancelled(async {
                            time::timeout(self.config.idle_timeout, self.udp.send_to(packet, dst))
                                .await
                                .map_err(|_| MoqClientError::Timeout(TimeoutStage::DatagramWrite))
                        })
                        .await?
                }
                other => other,
            };
            check_datagram(sent, size)?;
            self.bytes_sent = self.bytes_sent.saturating_add(size as u64);
        }
        Ok(Some(clock_now()))
    }

    /// WT-17 §6. Keep the socket for CONNECT credit, retransmissions and the
    /// peer's FIN, without extending any business operation or its outcome.
    async fn flush_close(&mut self) -> MoqClientResult<()> {
        let Some(deadline) = self.engine.close_deadline() else {
            return self.flush_datagrams().await.map(drop);
        };
        time::timeout_at(time::Instant::from_std(deadline), async {
            loop {
                // A terminal application event is already accounted for. It
                // must not force an immediate-wakeup loop while waiting on QUIC.
                self.engine.poll_events();
                let next = self.flush_datagrams().await?;
                if self.engine.close_deadline().is_none() {
                    return Ok(());
                }
                tokio::select! {
                    result = self.receive() => result?,
                    () = sleep_until_optional(next) => self.engine.handle_timeout(clock_now()),
                }
            }
        })
        .await
        .unwrap_or(Ok(()))
    }

    /// Media completion is decided by the protocol before this point. A
    /// best-effort transport close must never replace that terminal result.
    pub(in crate::client) async fn finish_io<R>(
        mut self,
        result: MoqClientResult<R>,
    ) -> (MoqClientResult<R>, u64, u64) {
        let reason = match &result {
            Ok(_) => "client complete",
            Err(MoqClientError::Timeout(_)) => "client timeout",
            Err(MoqClientError::ClientUtils(client_utils::errors::ClientUtilsError::Cancelled)) => {
                "client cancelled"
            }
            Err(_) => "client failed",
        };
        self.engine.close(clock_now(), reason);
        // A setup timeout must still send its CONNECTION_CLOSE.
        if let Err(error) = self.flush_close().await
            && !matches!(
                error,
                MoqClientError::ClientUtils(client_utils::errors::ClientUtilsError::Cancelled)
            )
        {
            log_failure!(
                WARN,
                "moq.connection.close",
                &error,
                error.diagnostic_or("client.moq"),
                "could not flush MoQ connection close"
            );
        }
        (result, self.bytes_received, self.bytes_sent)
    }

    // Freeze protocol progress before the terminal close. The wire byte
    // totals still include close traffic, and sink drain can finish later.
    async fn finish_measured(
        self,
        result: MoqClientResult<()>,
    ) -> (MoqClientResult<()>, MoqSessionReport) {
        let frames_published = self.engine.frames_published();
        let setup_progress = self.engine.setup_progress();
        let late_objects = self.engine.late_objects();
        let first_late_object = self.engine.first_late_object();
        let (result, bytes_received, bytes_sent) = self.finish_io(result).await;
        (
            result,
            MoqSessionReport {
                setup_progress,
                late_objects,
                first_late_object,
                frames_delivered: 0,
                frames_published,
                bytes_received,
                bytes_sent,
            },
        )
    }

    pub(in crate::client) async fn finish_report(
        self,
        result: MoqClientResult<()>,
        frames_delivered: u64,
    ) -> MoqClientResult<MoqSessionReport> {
        let (result, report) = self.finish_measured(result).await;
        result.map(|()| MoqSessionReport {
            frames_delivered,
            ..report
        })
    }
}

fn check_datagram(result: std::io::Result<usize>, expected: usize) -> MoqClientResult<()> {
    let written = result.ctx(MoqClientError::Socket, |error| {
        frame!("moq.udp.send", expected).with_reason(error.diagnostic())
    })?;
    if written != expected {
        return Err(MoqClientError::ShortDatagram { written, expected });
    }
    Ok(())
}

fn clock_now() -> Instant {
    time::Instant::now().into_std()
}

async fn sleep_until_optional(deadline: Option<Instant>) {
    match deadline {
        Some(d) => time::sleep_until(time::Instant::from_std(d)).await,
        None => pending().await,
    }
}

#[cfg(test)]
mod tests;
