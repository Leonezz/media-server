use std::time::Instant;

use observability::{
    Introspectable, LatencyWindow, RateWindow, StallTracker, StateCell, ThrottledCell,
};

use crate::engine::underlay_engine::MoqUnderlayKind;

use super::models::{
    MoqControlSnapshot, MoqSessionRole, MoqSessionSnapshot, MoqTrackSnapshot, MoqTransportSnapshot,
};

#[derive(Debug)]
pub struct MoqSessionNode {
    pub role: StateCell<MoqSessionRole>,
    pub stream_id: StateCell<String>,
    pub transport: StateCell<MoqTransportSnapshot>,
    pub control: StateCell<MoqControlSnapshot>,
    pub tx_rate: RateWindow,
    pub rx_rate: RateWindow,
    pub pipeline_latency: LatencyWindow,
    pub delivery_stall: StallTracker,
    pub tracks: ThrottledCell<Vec<MoqTrackSnapshot>>,
}

impl MoqSessionNode {
    pub fn new(
        underlay: MoqUnderlayKind,
        alpn: String,
        negotiated_version: String,
        peer_addr: String,
    ) -> Self {
        Self {
            role: StateCell::with_initial(MoqSessionRole::Connecting),
            stream_id: StateCell::new(),
            transport: StateCell::with_initial(MoqTransportSnapshot {
                underlay,
                alpn,
                negotiated_version,
                peer_addr,
                rtt_ms: 0.0,
                cwnd_bytes: 0,
                lost_packets: 0,
                sent_packets: 0,
                congestion_events: 0,
                udp_rx_bytes: 0,
                udp_tx_bytes: 0,
            }),
            control: StateCell::with_initial(MoqControlSnapshot::default()),
            tx_rate: RateWindow::new(),
            rx_rate: RateWindow::new(),
            pipeline_latency: LatencyWindow::new(),
            delivery_stall: StallTracker::new(),
            tracks: ThrottledCell::new(),
        }
    }
}

impl Introspectable for MoqSessionNode {
    const KIND: &'static str = "moq_session";
    type Snapshot = MoqSessionSnapshot;

    fn inspect(&self, now: Instant) -> Self::Snapshot {
        let role = self.role.get_cloned().unwrap_or_default();
        let stream_id = self.stream_id.get_cloned();
        let transport = self.transport.get_cloned().unwrap_or(MoqTransportSnapshot {
            underlay: MoqUnderlayKind::RawQuic,
            alpn: String::new(),
            negotiated_version: String::new(),
            peer_addr: String::new(),
            rtt_ms: 0.0,
            cwnd_bytes: 0,
            lost_packets: 0,
            sent_packets: 0,
            congestion_events: 0,
            udp_rx_bytes: 0,
            udp_tx_bytes: 0,
        });
        let control = self.control.get_cloned().unwrap_or_default();
        let rx_bitrate_kbps = self.rx_rate.snapshot(now).kbps();
        let tx_bitrate_kbps = self.tx_rate.snapshot(now).kbps();

        MoqSessionSnapshot {
            role,
            stream_id,
            transport,
            control,
            bitrate_kbps: rx_bitrate_kbps + tx_bitrate_kbps,
            rx_bitrate_kbps,
            tx_bitrate_kbps,
            pipeline_latency: self.pipeline_latency.snapshot(),
            delivery_stall: self.delivery_stall.snapshot_if_started(now),
            tracks: self.tracks.get_cloned().unwrap_or_default(),
        }
    }
}
