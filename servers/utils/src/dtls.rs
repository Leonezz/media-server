//! Pure Sans-I/O DTLS 1.2 server session wrapper built on `dimpl` for STUNS and TURNS over UDP.

use std::{sync::Arc, time::Instant};

use dimpl::{Config, Dtls, DtlsCertificate, Output, crypto::rust_crypto};
use yams_diagnostics::{ResultExt, frame, reason};

use crate::tls::{ServerTlsError, ServerTlsResult};

/// Output emitted by a single synchronous DTLS state-machine step.
#[derive(Debug, Default)]
pub struct DtlsStepOutput {
    pub packets_to_send: Vec<Vec<u8>>,
    pub app_packets: Vec<Vec<u8>>,
    pub connected: bool,
    pub closed: bool,
    pub next_timeout: Option<Instant>,
}

/// Per-peer DTLS 1.2 server endpoint carrying application datagrams (no async runtime or sockets).
pub struct ServerDtlsSession {
    dtls: Dtls,
    connected: bool,
    closed: bool,
    next_timeout: Option<Instant>,
    poll_buf: Vec<u8>,
}

impl ServerDtlsSession {
    pub fn new(cert: DtlsCertificate, now: Instant) -> ServerTlsResult<Self> {
        let config = Arc::new(
            Config::builder()
                .with_crypto_provider(rust_crypto::default_provider())
                .build()
                .ctx(ServerTlsError::DtlsConfig, |_| {
                    frame!("dtls.server.configure").with_reason(reason!("dtls.config"))
                })?,
        );
        let mut dtls = Dtls::new_12(config, cert, now);
        dtls.set_active(false);
        Ok(Self {
            dtls,
            connected: false,
            closed: false,
            next_timeout: None,
            poll_buf: vec![0u8; 4096],
        })
    }

    pub fn is_connected(&self) -> bool {
        self.connected
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn next_timeout(&self) -> Option<Instant> {
        if self.closed || self.connected {
            None
        } else {
            self.next_timeout
        }
    }

    pub fn handle_packet(
        &mut self,
        now: Instant,
        packet: &[u8],
    ) -> ServerTlsResult<DtlsStepOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ServerTlsError::DtlsTimer, |_| {
                frame!("dtls.server.advance").with_reason(reason!("dtls.timer"))
            })?;
        self.dtls
            .handle_packet(packet)
            .ctx(ServerTlsError::DtlsPacket, |_| {
                frame!("dtls.server.receive", bytes = packet.len())
                    .with_reason(reason!("dtls.packet"))
            })?;
        Ok(self.drain_output())
    }

    pub fn handle_timeout(&mut self, now: Instant) -> ServerTlsResult<DtlsStepOutput> {
        self.dtls
            .handle_timeout(now)
            .ctx(ServerTlsError::DtlsTimer, |_| {
                frame!("dtls.server.advance").with_reason(reason!("dtls.timer"))
            })?;
        Ok(self.drain_output())
    }

    pub fn send_app_data(&mut self, data: &[u8]) -> ServerTlsResult<Vec<Vec<u8>>> {
        self.dtls
            .send_application_data(data)
            .ctx(ServerTlsError::DtlsWrite, |_| {
                frame!("dtls.server.write", bytes = data.len()).with_reason(reason!("dtls.write"))
            })?;
        Ok(self.drain_output().packets_to_send)
    }

    pub fn close_notify(&mut self) -> ServerTlsResult<Vec<Vec<u8>>> {
        self.dtls.close().ctx(ServerTlsError::DtlsWrite, |_| {
            frame!("dtls.server.close").with_reason(reason!("dtls.write"))
        })?;
        self.closed = true;
        Ok(self.drain_output().packets_to_send)
    }

    fn drain_output(&mut self) -> DtlsStepOutput {
        let mut out = DtlsStepOutput::default();
        loop {
            match self.dtls.poll_output(&mut self.poll_buf) {
                Output::Packet(bytes) => out.packets_to_send.push(bytes.to_vec()),
                Output::BufferTooSmall { needed } => self.poll_buf.resize(needed, 0),
                Output::Timeout(deadline) => {
                    self.next_timeout = Some(deadline);
                    out.next_timeout = Some(deadline);
                    break;
                }
                Output::Connected => {
                    self.connected = true;
                    out.connected = true;
                }
                Output::ApplicationData(bytes) => out.app_packets.push(bytes.to_vec()),
                Output::CloseNotify => {
                    self.closed = true;
                    self.next_timeout = None;
                    out.closed = true;
                    break;
                }
                _ => {}
            }
        }
        out
    }
}
