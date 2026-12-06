use crate::{
    errors::{RtpSessionError, RtpSessionResult},
    rtcp_context::{RtcpContext, RtpSessionObserver},
    rtcp_observer::RtcpObserver,
    rtp_observer::RtpObserver,
    snapshot::{RtpInboundTrackSnapshot, RtpOutboundTrackSnapshot},
};
use futures::{FutureExt, SinkExt, StreamExt, select};
use observability::RateWindow;
use rtp_formats::{
    packet::{RtpTrivialPacket, framed::RtpTrivialPacketFramed},
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket, framed::RtcpPacketFramed},
};
use std::{
    io,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{
    RwLock,
    mpsc::{self, error::TryRecvError},
};
use unified_io::{UnifiedIO, UnifiyStreamed};
use utils::traits::dynamic_sized_packet::DynamicSizedPacket;

pub enum RtpSessionCommand {
    Stop,
    Start,
    Rtp(RtpTrivialPacket),
    Rtcp(RtcpPacket),
}

#[derive(Clone)]
pub struct RtpSessionInspectHandle {
    rtcp_context: Arc<RwLock<RtcpContext>>,
    bytes_rate: Arc<RateWindow>,
    payload_type: Option<u8>,
    codec: Option<String>,
}

impl RtpSessionInspectHandle {
    pub fn with_codec(mut self, payload_type: Option<u8>, codec: Option<String>) -> Self {
        self.payload_type = payload_type;
        self.codec = codec;
        self
    }

    pub fn inspect_inbound(&self, now: Instant) -> Option<RtpInboundTrackSnapshot> {
        let ctx = self.rtcp_context.try_read().ok()?;
        let remote = ctx.remote_participant(None);
        let rate = self.bytes_rate.snapshot(now);
        Some(RtpInboundTrackSnapshot {
            ssrc: remote.map_or(ctx.ssrc(), |p| p.ssrc()),
            payload_type: self.payload_type,
            codec: self.codec.clone(),
            clock_rate: ctx.clockrate(),
            packets_rx: remote.map_or(0, |p| p.rtp_packets_sent()),
            bytes_rx: remote.map_or(rate.total, |p| p.rtp_bytes_sent()),
            bitrate_kbps: rate.kbps(),
            fraction_lost: remote.map_or(0.0, |p| p.observable_fraction_lost()),
            cumulative_lost: remote.map_or(0, |p| p.rtp_cumulative_packets_lost_report()),
            extended_max_seq: remote.map_or(0, |p| p.extended_max_seq()),
            jitter_ms: remote.map_or(0.0, |p| p.interarrival_jitter_ms()),
            rr_tx_count: ctx.rr_tx_count,
            sr_rx_count: ctx.sr_rx_count,
            nack_tx_count: 0,
            pli_tx_count: 0,
            remb_tx_bps: None,
            ..Default::default()
        })
    }

    pub fn inspect_outbound(&self, now: Instant) -> Option<RtpOutboundTrackSnapshot> {
        let ctx = self.rtcp_context.try_read().ok()?;
        let self_p = ctx.self_participant();
        let rate = self.bytes_rate.snapshot(now);
        Some(RtpOutboundTrackSnapshot {
            ssrc: ctx.ssrc(),
            payload_type: self.payload_type,
            codec: self.codec.clone(),
            clock_rate: ctx.clockrate(),
            packets_tx: self_p.map_or(0, |p| p.rtp_packets_sent()),
            bytes_tx: self_p.map_or(rate.total, |p| p.rtp_bytes_sent()),
            bitrate_kbps: rate.kbps(),
            history_buffered_pkts: 0,
            sr_tx_count: ctx.sr_tx_count,
            rr_rx_count: ctx.rr_rx_count,
            peer_reported_fraction_lost: ctx.peer_reported_fraction_lost,
            peer_reported_cumulative_lost: ctx.peer_reported_cumulative_lost,
            rtt_ms: ctx.last_rtt_ms,
            nack_rx_count: 0,
            retransmitted_pkts: 0,
            pli_rx_count: 0,
            fir_rx_count: 0,
            ..Default::default()
        })
    }
}

pub struct RtpSession {
    command_rx: Arc<RwLock<mpsc::Receiver<RtpSessionCommand>>>,
    // received rtp packets from rtp_io, and send them to application level through rtp_tx
    rtp_tx: Option<mpsc::Sender<RtpTrivialPacket>>,
    // rtp and rtcp observer
    rtcp_context: Arc<RwLock<RtcpContext>>,
    bytes_rate: Arc<RateWindow>,
}

impl RtpSession {
    pub fn new(
        ssrc: u32,
        cname: Option<String>,
        session_bandwidth: u64,
        rtp_clockrate: u64,
        command_rx: mpsc::Receiver<RtpSessionCommand>,
        rtp_tx: Option<mpsc::Sender<RtpTrivialPacket>>,
    ) -> Self {
        Self {
            command_rx: Arc::new(RwLock::new(command_rx)),
            rtp_tx,
            rtcp_context: Arc::new(RwLock::new(RtcpContext::new(
                session_bandwidth,
                rtp_clockrate,
                cname,
                ssrc,
            ))),
            bytes_rate: Arc::new(RateWindow::new()),
        }
    }

    pub fn inspect_handle(&self) -> RtpSessionInspectHandle {
        RtpSessionInspectHandle {
            rtcp_context: Arc::clone(&self.rtcp_context),
            bytes_rate: Arc::clone(&self.bytes_rate),
            payload_type: None,
            codec: None,
        }
    }

    pub async fn run(
        &mut self,
        send: bool,
        rtp_io: Pin<Box<dyn UnifiedIO>>,
        rtcp_io: Pin<Box<dyn UnifiedIO>>,
    ) -> RtpSessionResult<()> {
        let (rtp_sender, rtp_receiver) = mpsc::channel(1000);
        let (rtcp_sender, rtcp_receiver) = mpsc::channel(1000);
        select! {
            result = Self::run_rtp(send, rtp_io, self.rtcp_context.clone(), self.bytes_rate.clone(), self.rtp_tx.clone(), rtp_receiver).fuse() => {
                if let Err(err) = &result {
                    tracing::error!("rtp thread got error: {}", err);
                }
                tracing::info!("rtp session is about to exit because rtp thread exited, {:?}", result);
                result
            }
            result = Self::run_rtcp(send, rtcp_io, self.rtcp_context.clone(), rtcp_receiver).fuse() => {
                if let Err(err) = &result {
                    tracing::error!("rtcp thread got error: {}", err);
                }
                tracing::info!("rtp session is about to exit because rtcp thread exited, {:?}", result);
                result
            }
            result = Self::run_command(self.command_rx.clone(), rtp_sender, rtcp_sender).fuse() => {
                if let Err(err) = &result && !matches!(err, RtpSessionError::GracefulExit) {
                    tracing::error!("command thread got error: {}", err);
                }
                tracing::info!("rtp session is about to exit because command thread exited, {:?}", result);
                result
            }

        }
    }

    async fn run_rtp(
        send: bool,
        rtp_io: Pin<Box<dyn UnifiedIO>>,
        rtcp_context: Arc<RwLock<RtcpContext>>,
        bytes_rate: Arc<RateWindow>,
        rtp_tx: Option<mpsc::Sender<RtpTrivialPacket>>,
        mut rtp_rx: mpsc::Receiver<RtpTrivialPacket>,
    ) -> RtpSessionResult<()> {
        let mut io = UnifiyStreamed::new(rtp_io, RtpTrivialPacketFramed);
        if send {
            loop {
                match rtp_rx.recv().await {
                    None => {
                        return Err(RtpSessionError::RtpPacketChannelDisconnected);
                    }
                    Some(packet) => {
                        bytes_rate.add(packet.get_packet_bytes_count() as u64);
                        rtcp_context
                            .write()
                            .await
                            .on_rtp_packet_sent(&packet, SystemTime::now());
                        io.send(packet).await?;
                    }
                }
            }
        } else if let Some(rtp_tx) = rtp_tx {
            loop {
                let packet = Self::receive_rtp(&mut io).await?;
                bytes_rate.add(packet.get_packet_bytes_count() as u64);
                rtcp_context
                    .write()
                    .await
                    .on_rtp_packet_received(&packet, SystemTime::now());
                rtp_tx
                    .send_timeout(packet, Duration::from_secs(1))
                    .await
                    .map_err(|_| RtpSessionError::RtpPacketChannelDisconnected)?;

                // rtp packets might be received from commands channel
                match rtp_rx.try_recv() {
                    Err(TryRecvError::Disconnected) => {
                        return Err(RtpSessionError::RtpPacketChannelDisconnected);
                    }
                    Err(_) => {}
                    Ok(packet) => {
                        io.send(packet).await?;
                    }
                }
            }
        } else {
            Err(RtpSessionError::InvalidRtpSessionConfiguration(
                "rtp session is configured to receive rtp packets, but no rtp packet channel is provided"
                    .to_string(),
            ))
        }
    }

    async fn run_rtcp(
        send: bool,
        rtcp_io: Pin<Box<dyn UnifiedIO>>,
        rtcp_context: Arc<RwLock<RtcpContext>>,
        mut rtcp_rx: mpsc::Receiver<RtcpPacket>,
    ) -> RtpSessionResult<()> {
        let mut io = UnifiyStreamed::new(rtcp_io, RtcpPacketFramed);
        let mut rtcp_buffer = Vec::new();
        loop {
            if !send {
                let packet = Self::receive_rtcp(&mut io).await?;
                rtcp_context
                    .write()
                    .await
                    .on_rtcp_compound_packet_received(&packet, SystemTime::now());
            }
            match rtcp_rx.try_recv() {
                Err(TryRecvError::Disconnected) => {
                    return Err(RtpSessionError::RtcpPacketChannelDisconnected);
                }
                Err(_) => {}
                Ok(packet) => {
                    rtcp_buffer.push(packet);
                }
            }

            let now = SystemTime::now();
            {
                rtcp_context.write().await.check_timeout();
                if !rtcp_context.read().await.timed_out(now) {
                    if send {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    continue;
                }
            }
            let packet = rtcp_context.read().await.generate_rtcp_compound_packet(
                now,
                false,
                None,
                rtcp_buffer.clone(),
            )?;
            rtcp_buffer.clear();
            io.send(packet.clone()).await?;
            rtcp_context
                .write()
                .await
                .on_rtcp_compound_packet_sent(&packet, now);
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    }

    async fn run_command(
        command_rx: Arc<RwLock<mpsc::Receiver<RtpSessionCommand>>>,
        rtp_tx: mpsc::Sender<RtpTrivialPacket>,
        rtcp_tx: mpsc::Sender<RtcpPacket>,
    ) -> RtpSessionResult<()> {
        loop {
            match command_rx.write().await.recv().await {
                None => {
                    return Err(RtpSessionError::IoError(io::Error::new(
                        io::ErrorKind::ConnectionAborted,
                        "connect aborted by peer".to_string(),
                    )));
                }
                Some(command) => match command {
                    RtpSessionCommand::Start => {
                        tracing::info!("rtp session is starting");
                    }
                    RtpSessionCommand::Stop => {
                        tracing::info!("rtp session is grecefully stopping");
                        return Err(RtpSessionError::GracefulExit);
                    }
                    RtpSessionCommand::Rtp(packet) => rtp_tx
                        .send_timeout(packet, Duration::from_secs(1))
                        .await
                        .map_err(|err| {
                            RtpSessionError::SendRtpPacketToChannelFailed(format!("{}", err))
                        })?,
                    RtpSessionCommand::Rtcp(packet) => rtcp_tx
                        .send_timeout(packet, Duration::from_secs(1))
                        .await
                        .map_err(|err| {
                            RtpSessionError::SendRtcpPacketToChannelFailed(format!("{}", err))
                        })?,
                },
            }
        }
    }

    pub async fn with_observer(self, observer: Box<dyn RtpSessionObserver>) -> Self {
        self.rtcp_context.write().await.with_observer(observer);
        self
    }

    async fn receive_rtp(
        rtp_io: &mut UnifiyStreamed<RtpTrivialPacketFramed>,
    ) -> RtpSessionResult<RtpTrivialPacket> {
        let packet = rtp_io.next().await;
        match packet {
            None => Err(RtpSessionError::IoError(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "connect aborted by peer".to_string(),
            ))),
            Some(Err(err)) => Err(err.into()),
            Some(Ok(packet)) => Ok(packet),
        }
    }

    async fn receive_rtcp(
        rtcp_io: &mut UnifiyStreamed<RtcpPacketFramed>,
    ) -> RtpSessionResult<RtcpCompoundPacket> {
        let packet = rtcp_io.next().await;
        match packet {
            None => Err(RtpSessionError::IoError(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "connect aborted by peer".to_string(),
            ))),
            Some(Err(err)) => Err(err.into()),
            Some(Ok(packet)) => Ok(packet),
        }
    }
}
