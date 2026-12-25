//! Shared RTSP IP multicast address pool, broadcaster task, and RAII member leases.
//!
//! One [`MulticastBroadcaster`] holds a single `StreamCenter` subscription for each
//! `(publication, layer, tracks)` group, packetizes frames once to the multicast RTP group,
//! scales RTCP `SR` intervals by active member count (RFC 3550 §6.2), and releases sockets plus
//! the group slot once the last [`MulticastMemberLease`] drops.

use std::{
    collections::{BTreeSet, HashMap},
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    num::NonZeroU16,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use rtp_adapter::{RtpEgressTrackEngine, sdp::RtpTrackSpec};
use rtp_session::{clock::ClockAnchor, track_engine::RtpTrackEngine};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::SDPMediaType,
};
use socket2::{Domain, Protocol, Socket, Type};
use stream_center::{
    events::{NegotiationSnapshot, PublicationKey, SubscribeRequest},
    gop::MediaFrame,
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{EffectiveTracks, EndpointInfo, PlaybackOptions};
use tokio::{net::UdpSocket, sync::Notify, task::JoinSet};
use tokio_util::sync::CancellationToken;
use utils::random::{random_u32, uniform_random_f64};
use wire_codec::WireEncode;
use yams_diagnostics::{Diagnostic, log_failure, reason};

use crate::errors::{RtspServerError, RtspServerResult};

const BASE_RTCP_INTERVAL: Duration = Duration::from_secs(1);
const MAX_RTCP_INTERVAL: Duration = Duration::from_secs(30);

/// Validated RTSP IPv4 multicast configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtspMulticastConfig {
    base_group: Ipv4Addr,
    group_count: NonZeroU16,
    base_port: u16,
    ttl: u8,
    interface: Ipv4Addr,
    loopback: bool,
}

impl RtspMulticastConfig {
    pub fn try_new(
        base_group: Ipv4Addr,
        group_count: NonZeroU16,
        base_port: u16,
        ttl: u8,
        interface: Ipv4Addr,
        loopback: bool,
    ) -> Result<Self, RtspServerError> {
        let octets = base_group.octets();
        if !base_group.is_multicast() || (octets[0] == 224 && octets[1] == 0 && octets[2] == 0) {
            return Err(RtspServerError::InvalidTransport(
                "multicast base_group must be a non-link-local multicast IPv4 address".into(),
            ));
        }
        let end_group = u32::from(base_group)
            .checked_add(u32::from(group_count.get() - 1))
            .map(Ipv4Addr::from)
            .filter(Ipv4Addr::is_multicast)
            .ok_or_else(|| {
                RtspServerError::InvalidTransport(
                    "multicast group pool overflows 239.255.255.255".into(),
                )
            })?;
        let _ = end_group;
        if base_port < 1024 || !base_port.is_multiple_of(2) {
            return Err(RtspServerError::InvalidTransport(
                "multicast base_port must be even and >= 1024".into(),
            ));
        }
        let total_ports = u32::from(group_count.get()) * 4;
        if u32::from(base_port) + total_ports > 65_535 {
            return Err(RtspServerError::InvalidTransport(
                "multicast port pool overflows u16".into(),
            ));
        }
        if ttl == 0 {
            return Err(RtspServerError::InvalidTransport(
                "multicast ttl must be >= 1".into(),
            ));
        }
        Ok(Self {
            base_group,
            group_count,
            base_port,
            ttl,
            interface,
            loopback,
        })
    }

    pub const fn loopback_test(base_group: Ipv4Addr, base_port: u16) -> Self {
        Self {
            base_group,
            group_count: NonZeroU16::new(8).expect("non-zero"),
            base_port,
            ttl: 1,
            interface: Ipv4Addr::LOCALHOST,
            loopback: true,
        }
    }

    #[inline]
    pub const fn ttl(&self) -> u8 {
        self.ttl
    }

    #[inline]
    pub const fn interface(&self) -> Ipv4Addr {
        self.interface
    }

    #[inline]
    pub const fn loopback(&self) -> bool {
        self.loopback
    }

    #[inline]
    pub const fn base_group(&self) -> Ipv4Addr {
        self.base_group
    }

    #[inline]
    pub const fn group_count(&self) -> NonZeroU16 {
        self.group_count
    }

    #[inline]
    pub const fn base_port(&self) -> u16 {
        self.base_port
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct MulticastKey {
    pub(crate) publication: PublicationKey,
    pub(crate) selected_layer: Option<String>,
    pub(crate) tracks: EffectiveTracks,
}

#[derive(Debug, Clone)]
pub(crate) struct MulticastTrackSpec {
    pub(crate) control_uri: String,
    pub(crate) media_type: SDPMediaType,
    pub(crate) rtpmap: RtpMap,
    pub(crate) fmtp: Option<FormatParameters>,
}

#[derive(Debug, Clone)]
pub(crate) struct MulticastTrackAssignment {
    pub(crate) control_uri: String,
    pub(crate) rtp_port: u16,
    pub(crate) rtcp_port: u16,
    pub(crate) ssrc: u32,
}

struct GroupCounters {
    leases: AtomicUsize,
    active_members: AtomicUsize,
    changed: Notify,
    closed: AtomicBool,
}

struct GroupEntry {
    slot: u16,
    group_ip: Ipv4Addr,
    ttl: u8,
    assignments: Vec<MulticastTrackAssignment>,
    counters: Arc<GroupCounters>,
}

struct RegistryInner {
    config: RtspMulticastConfig,
    groups: HashMap<MulticastKey, GroupEntry>,
    free_slots: BTreeSet<u16>,
    broadcasters: JoinSet<()>,
}

#[derive(Clone)]
pub(crate) struct MulticastRegistry {
    inner: Arc<Mutex<RegistryInner>>,
    center: StreamCenterHandle,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for MulticastRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("MulticastRegistry")
            .field("active_groups", &inner.groups.len())
            .field("free_slots", &inner.free_slots.len())
            .finish()
    }
}

impl MulticastRegistry {
    pub(crate) fn new(
        config: RtspMulticastConfig,
        center: StreamCenterHandle,
        shutdown: CancellationToken,
    ) -> Self {
        let free_slots = (0..config.group_count.get()).collect();
        Self {
            inner: Arc::new(Mutex::new(RegistryInner {
                config,
                groups: HashMap::new(),
                free_slots,
                broadcasters: JoinSet::new(),
            })),
            center,
            shutdown,
        }
    }

    pub(crate) fn join_or_create(
        &self,
        key: MulticastKey,
        tracks: &[MulticastTrackSpec],
        negotiation: NegotiationSnapshot,
        options: PlaybackOptions,
    ) -> RtspServerResult<MulticastMemberLease> {
        if tracks.is_empty() || tracks.len() > 2 {
            return Err(RtspServerError::InvalidTransport(
                "multicast supports 1 or 2 media tracks".into(),
            ));
        }

        let (config, slot, group_ip, assignments, counters, should_spawn) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = inner.groups.get(&key)
                && !existing.counters.closed.load(Ordering::Acquire)
            {
                existing.counters.leases.fetch_add(1, Ordering::AcqRel);
                return Ok(MulticastMemberLease {
                    registry: self.clone(),
                    key,
                    group_ip: existing.group_ip,
                    ttl: existing.ttl,
                    assignments: existing.assignments.clone(),
                    counters: Arc::clone(&existing.counters),
                    activated: false,
                });
            }

            let config = inner.config;
            let Some(slot) = inner.free_slots.pop_first() else {
                return Err(RtspServerError::InvalidTransport(
                    "multicast address pool exhausted".into(),
                ));
            };
            let group_ip = Ipv4Addr::from(u32::from(config.base_group) + u32::from(slot));
            let base_port = config.base_port + slot * 4;
            let assignments: Vec<MulticastTrackAssignment> = tracks
                .iter()
                .enumerate()
                .map(|(i, spec)| {
                    let rtp_port = base_port + (i as u16) * 2;
                    MulticastTrackAssignment {
                        control_uri: spec.control_uri.clone(),
                        rtp_port,
                        rtcp_port: rtp_port + 1,
                        ssrc: random_u32(),
                    }
                })
                .collect();
            let counters = Arc::new(GroupCounters {
                leases: AtomicUsize::new(1),
                active_members: AtomicUsize::new(0),
                changed: Notify::new(),
                closed: AtomicBool::new(false),
            });
            inner.groups.insert(
                key.clone(),
                GroupEntry {
                    slot,
                    group_ip,
                    ttl: config.ttl,
                    assignments: assignments.clone(),
                    counters: Arc::clone(&counters),
                },
            );
            (config, slot, group_ip, assignments, counters, true)
        };

        if should_spawn {
            let sockets = match bind_multicast_track_sockets(&config, group_ip, &assignments) {
                Ok(s) => s,
                Err(error) => {
                    self.release_group(&key, slot, &counters);
                    return Err(error);
                }
            };
            let prepared_tracks = match prepare_broadcaster_tracks(tracks, &assignments, sockets) {
                Ok(t) => t,
                Err(error) => {
                    self.release_group(&key, slot, &counters);
                    return Err(error);
                }
            };
            let broadcaster = MulticastBroadcaster {
                registry: self.clone(),
                key: key.clone(),
                slot,
                group_ip,
                interface: config.interface,
                counters: Arc::clone(&counters),
                center: self.center.clone(),
                negotiation,
                options,
                tracks: prepared_tracks,
                shutdown: self.shutdown.clone(),
            };
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.broadcasters.spawn(broadcaster.run());
        }

        Ok(MulticastMemberLease {
            registry: self.clone(),
            key,
            group_ip,
            ttl: config.ttl,
            assignments,
            counters,
            activated: false,
        })
    }

    fn release_group(&self, key: &MulticastKey, slot: u16, counters: &GroupCounters) {
        counters.closed.store(true, Ordering::Release);
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner
            .groups
            .get(key)
            .is_some_and(|entry| entry.slot == slot)
        {
            inner.groups.remove(key);
        }
        inner.free_slots.insert(slot);
    }

    pub(crate) async fn drain(&self) {
        loop {
            let next = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.broadcasters.try_join_next()
            };
            match next {
                Some(_) => continue,
                None => {
                    let empty = self
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .broadcasters
                        .is_empty();
                    if empty {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
}

/// RAII lease granting one RTSP session membership in a shared multicast group.
pub(crate) struct MulticastMemberLease {
    registry: MulticastRegistry,
    key: MulticastKey,
    group_ip: Ipv4Addr,
    ttl: u8,
    assignments: Vec<MulticastTrackAssignment>,
    counters: Arc<GroupCounters>,
    activated: bool,
}

impl std::fmt::Debug for MulticastMemberLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MulticastMemberLease")
            .field("group_ip", &self.group_ip)
            .field("ttl", &self.ttl)
            .field("activated", &self.activated)
            .field("tracks", &self.assignments.len())
            .finish()
    }
}

impl MulticastMemberLease {
    pub(crate) fn group_ip(&self) -> Ipv4Addr {
        self.group_ip
    }

    pub(crate) fn ttl(&self) -> u8 {
        self.ttl
    }

    pub(crate) fn assignment(&self, control_uri: &str) -> Option<&MulticastTrackAssignment> {
        self.assignments
            .iter()
            .find(|entry| entry.control_uri == control_uri)
    }

    pub(crate) fn activate(&mut self) {
        if !self.activated {
            self.activated = true;
            self.counters.active_members.fetch_add(1, Ordering::AcqRel);
            self.counters.changed.notify_waiters();
        }
    }

    pub(crate) fn matches(&self, key: &MulticastKey) -> bool {
        &self.key == key
    }
}

impl Drop for MulticastMemberLease {
    fn drop(&mut self) {
        if self.activated {
            self.counters.active_members.fetch_sub(1, Ordering::AcqRel);
        }
        let prev = self.counters.leases.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.counters.closed.store(true, Ordering::Release);
            self.counters.changed.notify_waiters();
        } else {
            self.counters.changed.notify_waiters();
        }
        let _ = &self.registry;
    }
}

struct TrackSockets {
    rtp_tx: UdpSocket,
    rtcp_sock: UdpSocket,
}

struct BroadcasterTrack {
    media_type: SDPMediaType,
    rtp_dest: SocketAddr,
    rtcp_dest: SocketAddr,
    sockets: TrackSockets,
    packetizer: RtpEgressTrackEngine,
    rtcp: RtpTrackEngine,
}

fn bind_multicast_track_sockets(
    config: &RtspMulticastConfig,
    group_ip: Ipv4Addr,
    assignments: &[MulticastTrackAssignment],
) -> RtspServerResult<Vec<TrackSockets>> {
    let mut out = Vec::with_capacity(assignments.len());
    for entry in assignments {
        let tx = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        tx.set_nonblocking(true)?;
        tx.set_multicast_if_v4(&config.interface)?;
        tx.set_multicast_ttl_v4(u32::from(config.ttl))?;
        tx.set_multicast_loop_v4(config.loopback)?;
        tx.bind(&SocketAddrV4::new(config.interface, 0).into())?;
        let rtp_tx = UdpSocket::from_std(tx.into())?;

        let rtcp = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        rtcp.set_reuse_address(true)?;
        #[cfg(unix)]
        rtcp.set_reuse_port(true)?;
        rtcp.set_nonblocking(true)?;
        rtcp.set_multicast_if_v4(&config.interface)?;
        rtcp.set_multicast_ttl_v4(u32::from(config.ttl))?;
        rtcp.set_multicast_loop_v4(config.loopback)?;
        rtcp.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, entry.rtcp_port).into())?;
        rtcp.join_multicast_v4(&group_ip, &config.interface)?;
        let rtcp_sock = UdpSocket::from_std(rtcp.into())?;

        out.push(TrackSockets { rtp_tx, rtcp_sock });
    }
    Ok(out)
}

fn prepare_broadcaster_tracks(
    specs: &[MulticastTrackSpec],
    assignments: &[MulticastTrackAssignment],
    sockets: Vec<TrackSockets>,
) -> RtspServerResult<Vec<BroadcasterTrack>> {
    let now = Instant::now();
    let anchor = ClockAnchor::now();
    let mut out = Vec::with_capacity(specs.len());
    for ((spec, assign), sock) in specs.iter().zip(assignments).zip(sockets) {
        let packetizer = RtpTrackSpec::negotiated(
            spec.rtpmap
                .encoding_name
                .parse::<rtp_formats::payload_types::RtpCodec>()?,
            spec.rtpmap.payload_type,
            spec.rtpmap.clock_rate as u32,
            spec.fmtp.as_ref().map(|f| f.params.as_str()),
        )?
        .packetizer(assign.ssrc, 1400)?;
        let rtcp = RtpTrackEngine::new_with_jitter(
            assign.ssrc,
            spec.rtpmap.clock_rate,
            250_000,
            Some(crate::SERVER_AGENT.to_owned()),
            0,
            anchor.reanchor_at(now),
            uniform_random_f64(0.5, 1.5),
        )
        .with_codec(spec.rtpmap.payload_type, spec.rtpmap.encoding_name.clone());
        let group_ip = sock
            .rtcp_sock
            .local_addr()
            .ok()
            .map(|_| Ipv4Addr::UNSPECIFIED);
        let _ = group_ip;
        out.push(BroadcasterTrack {
            media_type: spec.media_type.clone(),
            rtp_dest: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), assign.rtp_port),
            rtcp_dest: SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), assign.rtcp_port),
            sockets: sock,
            packetizer,
            rtcp,
        });
    }
    Ok(out)
}

/// Computes RFC 3550 §6.2 scaled RTCP sender-report interval based on active members.
pub fn scaled_rtcp_interval(active_members: usize) -> Duration {
    let count = active_members.max(1) as u32;
    (BASE_RTCP_INTERVAL * count).min(MAX_RTCP_INTERVAL)
}

struct MulticastBroadcaster {
    registry: MulticastRegistry,
    key: MulticastKey,
    slot: u16,
    group_ip: Ipv4Addr,
    interface: Ipv4Addr,
    counters: Arc<GroupCounters>,
    center: StreamCenterHandle,
    negotiation: NegotiationSnapshot,
    options: PlaybackOptions,
    tracks: Vec<BroadcasterTrack>,
    shutdown: CancellationToken,
}

impl MulticastBroadcaster {
    async fn run(mut self) {
        for track in &mut self.tracks {
            track.rtp_dest.set_ip(self.group_ip.into());
            track.rtcp_dest.set_ip(self.group_ip.into());
        }

        // Wait until at least one session commits PLAY or all leases drop.
        loop {
            if self.counters.leases.load(Ordering::Acquire) == 0 || self.shutdown.is_cancelled() {
                self.finish(None).await;
                return;
            }
            if self.counters.active_members.load(Ordering::Acquire) > 0 {
                break;
            }
            tokio::select! {
                _ = self.counters.changed.notified() => {}
                _ = self.shutdown.cancelled() => {
                    self.finish(None).await;
                    return;
                }
            }
        }

        let audio = self
            .tracks
            .iter()
            .any(|t| matches!(t.media_type, SDPMediaType::Audio));
        let video = self
            .tracks
            .iter()
            .any(|t| matches!(t.media_type, SDPMediaType::Video));
        let Ok(mut req) = SubscribeRequest::negotiated(
            PlayProtocol::RTSP,
            self.negotiation.clone(),
            self.options.clone(),
            audio,
            video,
        ) else {
            self.finish(None).await;
            return;
        };
        req.endpoint = EndpointInfo::new(Some(format!("mcast-{}", self.slot)), None);
        let mut subscription = match self.center.subscribe(req).await {
            Ok(sub) => sub,
            Err(error) => {
                log_failure!(
                    WARN,
                    "rtsp.multicast.subscribe",
                    &error,
                    error.reason(),
                    "RTSP multicast failed to subscribe",
                    slot = self.slot
                );
                self.finish(None).await;
                return;
            }
        };

        let mut next_rtcp = tokio::time::Instant::now()
            + scaled_rtcp_interval(self.counters.active_members.load(Ordering::Acquire));
        let mut rtcp_buf = [0u8; 2048];
        let mut waiting_keyframe = video;

        loop {
            if self.counters.leases.load(Ordering::Acquire) == 0 || self.shutdown.is_cancelled() {
                break;
            }
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => break,
                _ = self.counters.changed.notified() => {
                    if self.counters.leases.load(Ordering::Acquire) == 0 {
                        break;
                    }
                    let interval = scaled_rtcp_interval(self.counters.active_members.load(Ordering::Acquire));
                    next_rtcp = next_rtcp.min(tokio::time::Instant::now() + interval);
                }
                _ = tokio::time::sleep_until(next_rtcp) => {
                    let now = tokio::time::Instant::now().into_std();
                    for track in &mut self.tracks {
                        if let Ok(compound) = track.rtcp.build_rtcp_report(now, 1.0, Vec::new())
                            && let Ok(bytes) = compound.encode_to_bytes()
                        {
                            let _ = track.sockets.rtcp_sock.send_to(&bytes, track.rtcp_dest).await;
                        }
                    }
                    let members = self.counters.active_members.load(Ordering::Acquire);
                    next_rtcp = tokio::time::Instant::now() + scaled_rtcp_interval(members);
                }
                res = recv_any_rtcp(&self.tracks, &mut rtcp_buf) => {
                    if let Ok((idx, len)) = res {
                        let now = tokio::time::Instant::now().into_std();
                        let _ = self.tracks[idx].rtcp.on_inbound_rtcp_bytes(now, &rtcp_buf[..len]);
                    }
                }
                frame = subscription.recv() => match frame {
                    Ok(Some(frame)) => {
                        if waiting_keyframe && frame.is_video() && !frame.is_sequence_header() {
                            if frame.is_video_key_frame() {
                                waiting_keyframe = false;
                            } else {
                                continue;
                            }
                        }
                        self.send_frame(frame).await;
                    }
                    Ok(None) => break,
                    Err(error) => {
                        log_failure!(
                            WARN,
                            "rtsp.multicast.recv",
                            &error,
                            error.reason(),
                            "RTSP multicast subscription ended",
                            slot = self.slot
                        );
                        break;
                    }
                }
            }
        }

        self.finish(Some(subscription)).await;
    }

    async fn send_frame(&mut self, frame: MediaFrame) {
        let is_video = frame.is_video();
        let is_audio = frame.is_audio();
        let Some(track) = self.tracks.iter_mut().find(|t| {
            (is_video && matches!(t.media_type, SDPMediaType::Video))
                || (is_audio && matches!(t.media_type, SDPMediaType::Audio))
        }) else {
            return;
        };
        if frame.is_sequence_header() {
            if let Err(error) = track.packetizer.cache_config(frame) {
                log_failure!(
                    DEBUG,
                    "rtsp.multicast.config",
                    &error,
                    error.diagnostic_or("rtsp.multicast_config"),
                    "RTSP multicast skipped configuration frame",
                    slot = self.slot
                );
            }
            return;
        }
        if let Err(error) = track.packetizer.begin_frame(frame) {
            log_failure!(
                DEBUG,
                "rtsp.multicast.begin",
                &error,
                error.diagnostic_or("rtsp.multicast_packetize"),
                "RTSP multicast rejected frame",
                slot = self.slot
            );
            return;
        }
        let now = tokio::time::Instant::now().into_std();
        while track.packetizer.has_pending() {
            match track.packetizer.take_transport_batch() {
                Ok(packets) => {
                    for pkt in packets {
                        if let Ok(raw) = pkt.encode_to_bytes() {
                            track.rtcp.on_outbound_rtp(now, &pkt);
                            let _ = track.sockets.rtp_tx.send_to(&raw, track.rtp_dest).await;
                        }
                    }
                }
                Err(error) => {
                    track.packetizer.cancel_pending();
                    log_failure!(
                        DEBUG,
                        "rtsp.multicast.batch",
                        &error,
                        error.diagnostic_or("rtsp.multicast_batch"),
                        "RTSP multicast batch failed",
                        slot = self.slot
                    );
                    break;
                }
            }
        }
    }

    async fn finish(mut self, subscription: Option<stream_center::events::Subscription>) {
        let now = tokio::time::Instant::now().into_std();
        for track in &mut self.tracks {
            if let Ok(bye) = track.rtcp.build_bye(now, Some("group closed".to_owned()))
                && let Ok(bytes) = bye.encode_to_bytes()
            {
                let _ = track
                    .sockets
                    .rtcp_sock
                    .send_to(&bytes, track.rtcp_dest)
                    .await;
            }
            let _ = track
                .sockets
                .rtcp_sock
                .leave_multicast_v4(self.group_ip, self.interface);
        }
        if let Some(sub) = subscription
            && let Err(error) = sub.close().await
        {
            log_failure!(
                WARN,
                "rtsp.multicast.close",
                &error,
                reason!("rtsp.multicast_close"),
                "RTSP multicast subscription close failed",
                slot = self.slot
            );
        }
        self.registry
            .release_group(&self.key, self.slot, &self.counters);
    }
}

async fn recv_any_rtcp(tracks: &[BroadcasterTrack], buf: &mut [u8]) -> io::Result<(usize, usize)> {
    std::future::poll_fn(|cx| {
        for (idx, track) in tracks.iter().enumerate() {
            let mut rb = tokio::io::ReadBuf::new(buf);
            if let std::task::Poll::Ready(res) = track.sockets.rtcp_sock.poll_recv(cx, &mut rb) {
                res?;
                return std::task::Poll::Ready(Ok((idx, rb.filled().len())));
            }
        }
        std::task::Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicast_config_validates_bounds_and_rtcp_scaling() {
        assert!(
            RtspMulticastConfig::try_new(
                Ipv4Addr::new(127, 0, 0, 1),
                NonZeroU16::new(4).unwrap(),
                20_000,
                1,
                Ipv4Addr::LOCALHOST,
                true,
            )
            .is_err()
        );
        assert!(
            RtspMulticastConfig::try_new(
                Ipv4Addr::new(224, 0, 0, 1),
                NonZeroU16::new(4).unwrap(),
                20_000,
                1,
                Ipv4Addr::LOCALHOST,
                true,
            )
            .is_err()
        );
        assert!(
            RtspMulticastConfig::try_new(
                Ipv4Addr::new(239, 255, 10, 1),
                NonZeroU16::new(4).unwrap(),
                20_001,
                1,
                Ipv4Addr::LOCALHOST,
                true,
            )
            .is_err()
        );
        assert!(
            RtspMulticastConfig::try_new(
                Ipv4Addr::new(239, 255, 10, 1),
                NonZeroU16::new(4).unwrap(),
                20_000,
                0,
                Ipv4Addr::LOCALHOST,
                true,
            )
            .is_err()
        );
        let ok = RtspMulticastConfig::try_new(
            Ipv4Addr::new(239, 255, 10, 1),
            NonZeroU16::new(4).unwrap(),
            20_000,
            1,
            Ipv4Addr::LOCALHOST,
            true,
        )
        .unwrap();
        assert_eq!(ok.ttl(), 1);
        assert_eq!(scaled_rtcp_interval(0), Duration::from_secs(1));
        assert_eq!(scaled_rtcp_interval(3), Duration::from_secs(3));
        assert_eq!(scaled_rtcp_interval(100), MAX_RTCP_INTERVAL);
    }

    #[tokio::test]
    async fn loopback_multicast_socket_delivers_to_two_reuse_port_receivers() {
        let group = Ipv4Addr::new(239, 255, 42, 1);
        let port = 24_600;
        let bind_rx = || {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
            s.set_reuse_address(true).unwrap();
            #[cfg(unix)]
            s.set_reuse_port(true).unwrap();
            s.set_nonblocking(true).unwrap();
            s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())
                .unwrap();
            s.join_multicast_v4(&group, &Ipv4Addr::LOCALHOST).unwrap();
            UdpSocket::from_std(s.into()).unwrap()
        };
        let rx1 = bind_rx();
        let rx2 = bind_rx();

        let tx_sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        tx_sock.set_nonblocking(true).unwrap();
        tx_sock.set_multicast_if_v4(&Ipv4Addr::LOCALHOST).unwrap();
        tx_sock.set_multicast_ttl_v4(1).unwrap();
        tx_sock.set_multicast_loop_v4(true).unwrap();
        tx_sock
            .bind(&SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0).into())
            .unwrap();
        let tx = UdpSocket::from_std(tx_sock.into()).unwrap();

        let dest = SocketAddrV4::new(group, port);
        tx.send_to(b"hello-mcast", dest).await.unwrap();

        let mut b1 = [0u8; 32];
        let mut b2 = [0u8; 32];
        let (n1, _) = tokio::time::timeout(Duration::from_secs(2), rx1.recv_from(&mut b1))
            .await
            .expect("rx1 timed out")
            .unwrap();
        let (n2, _) = tokio::time::timeout(Duration::from_secs(2), rx2.recv_from(&mut b2))
            .await
            .expect("rx2 timed out")
            .unwrap();
        assert_eq!(&b1[..n1], b"hello-mcast");
        assert_eq!(&b2[..n2], b"hello-mcast");

        rx1.leave_multicast_v4(group, Ipv4Addr::LOCALHOST).unwrap();
        rx2.leave_multicast_v4(group, Ipv4Addr::LOCALHOST).unwrap();
    }
}
