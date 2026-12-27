//! A read-only handoff from the composition root. No polling, command
//! authority, event inbox or cached copy of the publication/relay registries.
use std::{num::NonZeroU16, sync::Arc, time::SystemTime};

use http_server::node::{NodeJob, NodeReader};
use media_event_dispatch::StateReader;
use media_events::{Listener, ListenerProtocol, ServerInfo, ServerState, Versioned, relay::Job};
use stream_center::stream_center::StreamCenterReader;
use stream_relay::RelayReader;
use uuid::Uuid;

use super::{Application, ServerProtocolsInfo};

#[derive(Clone)]
pub struct ServerReader {
    pub streams: StreamCenterReader,
    pub relays: Option<RelayReader>,
    pub(super) instance_id: Uuid,
    pub(super) started_at: SystemTime,
    pub(super) listeners: Arc<[Listener]>,
    pub(super) lifecycle: StateReader<ServerState>,
}

impl ServerReader {
    /// An abandoned owner cannot keep advertising readiness. An explicitly
    /// committed terminal state remains readable after the final join.
    pub fn server(&self) -> Option<ServerInfo> {
        let closed = self.lifecycle.has_changed().is_err();
        let state = self.lifecycle.snapshot();
        if closed && !matches!(state.value, ServerState::Stopped | ServerState::Failed) {
            return None;
        }
        Some(ServerInfo {
            instance_id: self.instance_id,
            started_at: self.started_at,
            state,
            listeners: if state.value == ServerState::Ready {
                self.listeners.clone()
            } else {
                Arc::default()
            },
        })
    }
}

impl NodeReader for ServerReader {
    fn server(&self) -> Option<ServerInfo> {
        if self.relays.as_ref().is_some_and(RelayReader::is_closed) {
            return None;
        }
        self.server()
    }

    fn streams(&self) -> &StreamCenterReader {
        &self.streams
    }

    fn relays(&self) -> Option<Versioned<Vec<NodeJob>>> {
        let jobs = self.relays.as_ref()?.jobs();
        Some(Versioned {
            revision: jobs.revision,
            value: jobs
                .value
                .into_iter()
                .map(|monitor| NodeJob {
                    state: monitor.state(),
                    job: Job {
                        id: monitor.id,
                        revision: monitor.revision,
                        admitted_at: monitor.admitted_at,
                        local: monitor.local,
                        direction: monitor.direction,
                        protocol: monitor.protocol,
                    },
                })
                .collect(),
        })
    }
}

impl Application {
    pub(super) fn transition(&self, next: ServerState) {
        self.lifecycle.commit(
            |state| {
                *state = next;
                *state
            },
            |commit, state| commit.server(state),
        );
    }
}

/// Use the same bound ports for discovery of the local node and its startup
/// announcement, including ephemeral GB28181 SIP endpoints.
pub(super) fn listeners(info: &ServerProtocolsInfo) -> Arc<[Listener]> {
    use ListenerProtocol::*;
    [
        (Http, info.http.enabled.then_some(info.http.port)),
        (Https, info.https.enabled.then_some(info.https.port)),
        (Http3, info.http3.enabled.then_some(info.http3.port)),
        (Rtmp, info.rtmp.enabled.then_some(info.rtmp.port)),
        (Rtmps, info.rtmps.enabled.then_some(info.rtmps.port)),
        (Rtsp, info.rtsp.enabled.then_some(info.rtsp.port)),
        (Rtsps, info.rtsps.enabled.then_some(info.rtsps.port)),
        (
            WebRtcUdp,
            info.webrtc_udp.enabled.then_some(info.webrtc_udp.port),
        ),
        (MoqUdp, info.moq.enabled.then_some(info.moq.port)),
        (MoqObjectRelayUdp, info.moq.object_relay_port),
        (SrtUdp, info.srt.enabled.then_some(info.srt.port)),
        (RistUdp, info.rist.enabled.then_some(info.rist.port)),
        (
            Gb28181Sip,
            info.gb28181.enabled.then_some(info.gb28181.port),
        ),
    ]
    .into_iter()
    .filter_map(|(protocol, port)| {
        Some(Listener {
            protocol,
            port: NonZeroU16::new(port?)?,
        })
    })
    .collect()
}

pub(super) fn announcement(listener: &Listener) -> String {
    use ListenerProtocol::*;
    let name = match listener.protocol {
        Http => "HTTP",
        Https => "HTTPS",
        Http3 => "HTTP/3",
        Rtmp => "RTMP",
        Rtmps => "RTMPS",
        Rtsp => "RTSP",
        Rtsps => "RTSPS",
        WebRtcUdp => "WebRTC UDP",
        MoqUdp => "MoQ UDP",
        MoqObjectRelayUdp => "MoQ Object Relay UDP",
        SrtUdp => "SRT UDP",
        RistUdp => "RIST UDP",
        Gb28181Sip => "GB28181 SIP",
    };
    format!("{name} {}", listener.port)
}
