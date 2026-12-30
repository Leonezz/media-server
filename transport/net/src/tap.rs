//! Zero-cost raw packet, handshake, signaling, and frame-lineage tap contracts (`WireTap`).
//!
//! Normal origin-pull / relay sessions instantiate clients with [`NoopTap`] (`ENABLED = false`),
//! compiling away all event allocations and copies via dead-code elimination. Diagnostic consumers
//! (`analyzer/*`) attach [`BoundedTap`], or custom implementations.

use std::{
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use futures::channel::mpsc as futures_mpsc;
use smallvec::SmallVec;
pub use stream_types::rtp::{
    RtpMapSource as TapRtpMapSource, RtpNegotiationId as TapRtpNegotiationId,
    RtpPayload as TapRtpPayload, RtpRtx as TapRtpRtx,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Wire direction relative to the local client endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TapDir {
    Tx,
    Rx,
}

/// The protocol selected by the manifest consumer, independent of URL and MIME type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestKind {
    HlsPlaylist,
    DashMpd,
}

/// Independent HTTP response parsers in one pull session. A concurrent pair
/// uses Primary and Companion until both responses finish or are dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum HttpResponseLane {
    #[default]
    Serial,
    Primary,
    Companion,
}

/// Raw HTTP/1 response body fragments, in consumption order, before dechunking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpBodyKind {
    /// A piece of a Content-Length or EOF-delimited body.
    Body,
    /// The complete size line, including extensions and CRLF, also for the last chunk.
    ChunkSize { size: usize },
    /// A piece of the current chunk, possibly smaller than its declared size.
    ChunkData,
    /// The CRLF following a non-empty chunk's data.
    ChunkDelimiter,
    /// Trailer fields including the final blank line, or just CRLF for no trailers.
    Trailers,
    /// Only on a terminal protocol error or EOF. The remaining bytes of the
    /// failed size line, data delimiter or trailer block, with no invented suffix.
    IncompleteChunk,
}

/// Monotonically increasing identifier of a raw transport unit within a single client session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TapUnitId(pub u64);

/// Shared only by writers of the same capture, including overlapping pulls.
/// Relaxed ordering suffices because the counters issue identities only.
/// The tap itself publishes the observations.
#[derive(Debug, Default)]
pub struct TapCaptureIds {
    next_unit: AtomicU64,
    next_frame: AtomicU64,
}

/// Per-session cursor issuing [`TapUnitId`]s and `frame_seq` numbers.
/// Move it across retries and lend it to nested transports. Cloning a local
/// cursor would issue the same identities twice.
#[derive(Debug, Default)]
pub struct TapSequencer {
    next_unit: u64,
    next_frame: u64,
    capture: Option<Arc<TapCaptureIds>>,
}

impl TapSequencer {
    /// Start an independent session. Use [`Self::for_tap`] where the recorder
    /// is already known, or [`Self::bind`] when a driver supplies it later.
    pub const fn new() -> Self {
        Self {
            next_unit: 0,
            next_frame: 0,
            capture: None,
        }
    }

    pub fn for_tap<T: WireTap>(tap: &T) -> Self {
        let mut sequencer = Self::new();
        sequencer.bind(tap);
        sequencer
    }

    /// Bind when the session first meets its tap. A transport retry transfers
    /// this sequencer intact and cannot reset either cursor.
    pub fn bind<T: WireTap>(&mut self, tap: &T) {
        if T::ENABLED && self.capture.is_none() && self.next_unit == 0 && self.next_frame == 0 {
            self.capture = tap.capture_ids();
        }
    }

    #[inline]
    pub fn next_unit_id(&mut self) -> TapUnitId {
        if let Some(ids) = &self.capture {
            return TapUnitId(ids.next_unit.fetch_add(1, Ordering::Relaxed));
        }
        let id = TapUnitId(self.next_unit);
        self.next_unit += 1;
        id
    }

    #[inline]
    pub fn next_frame_seq(&mut self) -> u64 {
        if let Some(ids) = &self.capture {
            return ids.next_frame.fetch_add(1, Ordering::Relaxed);
        }
        let seq = self.next_frame;
        self.next_frame += 1;
        seq
    }

    /// Lower bound on the sequence of any frame assembled after this snapshot.
    pub fn frame_cursor(&self) -> u64 {
        self.capture.as_ref().map_or(self.next_frame, |ids| {
            ids.next_frame.load(Ordering::Relaxed)
        })
    }
}

/// Underlying wire transport carrying an RTP or RTCP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpWireTransport {
    Udp {
        local: SocketAddr,
        remote: SocketAddr,
    },
    TcpInterleaved {
        channel: u8,
    },
}

/// Tier 1: Connection & cryptographic/protocol handshake events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapHandshakeEvent {
    TcpConnected {
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        duration: Duration,
    },
    TlsEstablished {
        protocol_version: &'static str,
        cipher_suite: &'static str,
        alpn: Option<Vec<u8>>,
        peer_certs_der: Vec<Bytes>,
    },
    StunTransaction {
        tx_id: [u8; 12],
        direction: TapDir,
        peer_addr: SocketAddr,
        is_retransmit: bool,
        rtt: Option<Duration>,
        raw: Bytes,
    },
    TurnLifecycle {
        stage: &'static str,
        server_addr: SocketAddr,
        relayed_addr: Option<SocketAddr>,
        detail: String,
    },
    RtmpHandshake {
        step: &'static str,
        direction: TapDir,
        raw: Bytes,
    },
    IcePairCheck {
        local_cand: String,
        remote_cand: String,
        direction: TapDir,
        rtt: Option<Duration>,
        nominated: bool,
    },
    DtlsEstablished {
        protocol_version: &'static str,
        srtp_profile: String,
        peer_fingerprint: String,
        peer_cert_len: Option<usize>,
        srtp_keying_material: Option<Vec<u8>>,
    },
    QuicEstablished {
        underlay: &'static str,
        alpn: String,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
    },
    SrtEstablished {
        local_addr: SocketAddr,
        peer_addr: SocketAddr,
        socket_id: u32,
        peer_socket_id: u32,
        latency_ms: u16,
        encrypted: bool,
    },
}

/// Tier 2: Raw signaling dialog transcripts.
#[derive(Debug, Clone, PartialEq)]
pub enum TapSignalingEvent {
    /// SIP signaling metadata only. Request URIs, all headers (including
    /// Digest credentials), reason phrases and bodies never enter the tap.
    SipControl {
        direction: TapDir,
        status_code: Option<u16>,
        bytes: usize,
    },
    HttpRawHead {
        direction: TapDir,
        status_code: Option<u16>,
        raw_head: Bytes,
    },
    Sdp {
        kind: &'static str,
        direction: TapDir,
        sdp_text: Arc<str>,
        /// Identifies the remote description considered by a receiving client.
        /// A description alone does not mean any track was configured.
        negotiation: Option<TapRtpNegotiationId>,
    },
    RtspControl {
        direction: TapDir,
        summary: String,
        raw_bytes: Bytes,
    },
    RtmpAmfCommand {
        direction: TapDir,
        csid: u32,
        msid: u32,
        amf_version: u8,
        name: Arc<str>,
        transaction_id: f64,
        raw_payload: Bytes,
    },
    MoqtControl {
        direction: TapDir,
        stream_id: u64,
        msg_kind: &'static str,
        raw_bytes: Bytes,
    },
    MsfCatalog {
        direction: TapDir,
        namespace: String,
        raw_json: Bytes,
    },
}

/// How a MOQT object reached the wire. A FETCH stream can carry either an
/// independent request or a Fill, even if the object has no subgroup ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapMoqDelivery {
    Subgroup {
        track_alias: u64,
        subgroup_id: u64,
    },
    Datagram {
        track_alias: u64,
    },
    Fetch {
        subgroup_id: Option<u64>,
    },
    Fill {
        /// Original SUBSCRIBE or PUBLISH, including when an update requested this Fill.
        subscription_id: u64,
        subgroup_id: Option<u64>,
    },
}

impl TapMoqDelivery {
    pub const fn subgroup_id(self) -> Option<u64> {
        match self {
            Self::Subgroup { subgroup_id, .. } => Some(subgroup_id),
            Self::Datagram { .. } => None,
            Self::Fetch { subgroup_id } | Self::Fill { subgroup_id, .. } => subgroup_id,
        }
    }
}

/// Tier 3: Protocol-specific indexing metadata attached to a raw [`TapEvent::TransportUnit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapTransportKind {
    FlvTag {
        tag_type: u8,
        timestamp_ms: u32,
        stream_id: u32,
    },
    MpegTsPacket {
        pid: u16,
        continuity_counter: u8,
        payload_unit_start: bool,
        has_adaptation: bool,
        has_payload: bool,
        discontinuity: bool,
        stream_offset: u64,
    },
    RtmpChunk {
        csid: u32,
        msid: u32,
        msg_type_id: u8,
        timestamp: u32,
        fmt: u8,
        raw_header: Bytes,
    },
    Rtp {
        transport: RtpWireTransport,
        ssrc: u32,
        payload_type: u8,
        seq: u16,
        timestamp: u32,
        marker: bool,
        is_rtx: bool,
    },
    Rtcp {
        transport: RtpWireTransport,
    },
    MoqObject {
        /// Live request ID or the FETCH_HEADER request ID. For an updated
        /// subscription's Fill this is the triggering REQUEST_UPDATE ID.
        request_id: u64,
        delivery: TapMoqDelivery,
        group_id: u64,
        object_id: u64,
        status: u8,
        loc_header: Bytes,
    },
    TurnData {
        peer_addr: SocketAddr,
        channel_number: Option<u16>,
    },
    IsobmffBox {
        box_type: [u8; 4],
        /// Present for input demuxers. Output muxers report their bytes only.
        position: Option<TapBoxPosition>,
    },
    SrtPacket {
        is_control: bool,
        seq_or_type: u32,
        timestamp_us: u32,
        dst_socket_id: u32,
    },
    RistGre {
        protocol_type: u16,
        src_port: Option<u16>,
        dst_port: Option<u16>,
    },
    Sctp {
        local_port: u16,
        remote_port: u16,
    },
    WebSocketFrame {
        opcode: u8,
        fin: bool,
    },
}

/// The first unit identifies a logical demux stream in the session-wide
/// sequencer. The offset is not a transport or a concatenated-capture offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapBoxPosition {
    pub stream: TapUnitId,
    pub init: Option<TapUnitId>,
    pub discontinuity_sequence: Option<u64>,
    pub offset: u64,
}

/// A container frame's original location. The initialization unit scopes
/// track IDs across independent representations and repeated initializations.
/// Data spans are relative to the last unit in FrameLineage::units.
#[cfg(feature = "media-lineage")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapSampleSource {
    pub init: TapUnitId,
    pub sample: media_core::sample::SampleSource,
    /// HLS media in the same discontinuity sequence shares one presentation
    /// clock, including separate audio renditions. Absent for plain ISO BMFF.
    pub discontinuity_sequence: Option<u64>,
}

/// Canonical SDP names projected from the receiver's validated codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapRtpCodec {
    Audio(&'static str),
    Video(&'static str),
}

pub type TapRtpTrackConfig = stream_types::rtp::RtpTrackConfig<TapRtpCodec>;

/// One observed RTP input. A generation starts at the first accepted unit
/// of a track's reorder window. Retired sources and unbound RTX probes need
/// not have an identifiable generation. No payload bytes are retained here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TapRtpSource {
    pub unit: TapUnitId,
    /// A receiver may survive multiple reorder generations. Never resolve
    /// a missing negotiation by looking up the last use of its track key.
    pub negotiation: Option<TapRtpNegotiationId>,
    pub track_key: u64,
    pub media_ssrc: Option<u32>,
    pub generation: Option<TapUnitId>,
}

pub use stream_types::{
    delivery::DeliveryStep as TapDeliveryStep,
    rtp::{RtpAdmission as TapRtpAdmission, RtxSkip as TapRtxSkip},
};

/// Source facts only the demuxer can supply at the point it commits a frame.
#[cfg(feature = "media-lineage")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapFrameSource {
    IsoBmff(TapSampleSource),
    /// Parameter bindings in a delivered AVC/HEVC record. Packet identity
    /// is independent of the RTP timestamp and the media sequence number.
    #[cfg(feature = "rtp-lineage")]
    RtpVideo(Box<TapRtpVideoSource>),
    /// AVC/HEVC parameter decisions from the demuxer's actual table.
    #[cfg(feature = "mpegts-lineage")]
    MpegTsVideo(Box<TapVideoSource>),
    #[cfg(feature = "mpegts-lineage")]
    MpegTsVvc(Box<TapVvcSource>),
    /// The adapter synthesized a configuration immediately before the AU.
    /// It shares the track identity and epoch, but owns no physical bytes.
    #[cfg(feature = "mpegts-lineage")]
    MpegTsVvcConfig {
        /// Logical base PID and the PID carrying the announcing AU.
        pid: u16,
        physical_pid: u16,
        config_generation: u64,
        discontinuity_sequence: Option<u64>,
        after_discontinuity: bool,
    },
}

#[cfg(feature = "rtp-lineage")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapRtpVideoSource {
    /// The receive operation that started this reader. It need not have
    /// supplied any of the declarations below (e.g. an early FEC repair).
    pub table: TapUnitId,
    /// Count of gaps confirmed by the ordered cursor within this reader.
    pub epoch: u64,
    /// Number of configurations published before or at this record.
    pub revision: u64,
    /// Last installation selected for this picture, before any tail changes.
    pub binding: u64,
    /// Half-open interval of producer decisions, including omitted entries.
    pub commits: std::ops::Range<u64>,
    /// Number of decisions preceding the last newly selected decoder snapshot.
    /// Zero promotes the previous tail, while None keeps the current binding.
    pub selected_after: Option<u64>,
    pub record: TapRtpVideoRecord,
    pub changes: Vec<codec_h26x::ParameterCommit<TapRtpParameter>>,
    /// Flattened decoder record ordinals, or original sample NAL ordinals.
    pub parameters: Vec<(usize, TapRtpParameter)>,
    pub omitted: bool,
}

#[cfg(feature = "rtp-lineage")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapRtpVideoRecord {
    Negotiated,
    Configuration,
    /// Number of leading NALs copied from a published decoder configuration.
    Picture {
        inserted_prefix: usize,
        /// A recovered picture may be intact while some packet identities are unknown.
        incomplete: bool,
    },
}

#[cfg(feature = "rtp-lineage")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TapRtpParameter {
    Negotiated,
    NotCaptured,
    BeforeGap,
    /// Recovery did not have a single observed datagram.
    NoUniquePacket,
    Packets {
        packet_nal: usize,
        units: SmallVec<[TapUnitId; 1]>,
        incomplete: bool,
    },
}

#[cfg(feature = "rtp-lineage")]
impl TapRtpVideoSource {
    fn sources(&self) -> impl Iterator<Item = &TapRtpParameter> {
        self.parameters
            .iter()
            .map(|(_, p)| p)
            .chain(self.changes.iter().map(|change| &change.source))
    }

    pub fn retained_records(&self) -> usize {
        self.parameters.len()
            + self.changes.len()
            + self
                .sources()
                .map(|source| match source {
                    TapRtpParameter::Packets { units, .. } => units.len(),
                    _ => 0,
                })
                .sum::<usize>()
    }

    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.parameters.capacity() * size_of::<(usize, TapRtpParameter)>()
            + self.changes.capacity() * size_of::<codec_h26x::ParameterCommit<TapRtpParameter>>()
            + self
                .sources()
                .map(|source| match source {
                    TapRtpParameter::Packets { units, .. } if units.spilled() => {
                        units.capacity() * size_of::<TapUnitId>()
                    }
                    _ => 0,
                })
                .sum::<usize>()
    }
}

/// Configurations identify their PES but leave its decisions for the next
/// picture. A segmented client can replace or suppress a synthesized config.
#[cfg(feature = "mpegts-lineage")]
#[derive(Clone, PartialEq, Eq)]
pub struct TapVideoSource {
    pub pid: u16,
    pub discontinuity_sequence: Option<u64>,
    /// First PES of this parameter table, in the demuxer's packet domain.
    pub first_packet: u64,
    /// Session-wide identity of that packet, even after local counters restart.
    pub table_unit: Option<TapUnitId>,
    /// First packet of the PES that produced this configuration or picture.
    pub packet_seq: u64,
    /// Previous demuxed picture's frame_seq on this table. The sink may have
    /// skipped it even though its parameter decisions took effect.
    pub previous_picture: Option<u64>,
    /// Unmapped TS packets of this frame, excluded from FrameLineage::units.
    pub missing_packets: usize,
    /// Standalone parameter PES since the preceding picture, in source order.
    pub pending: Vec<TapVideoPes>,
    /// Present only on the picture, including pictures with no parameter NALs.
    pub sample: Option<TapVideoPes>,
    /// Standalone decisions lost to missing packet mappings or retention limits.
    pub omitted: usize,
}

#[cfg(feature = "mpegts-lineage")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TapVideoPes {
    pub packet_seq: u64,
    pub previous_update: Option<u64>,
    /// Clock epoch of this PES, independent of the picture carrying it.
    pub discontinuity_sequence: Option<u64>,
    pub after_discontinuity: bool,
    /// The demuxer emitted a synthesized configuration for this PES.
    pub configuration: bool,
    pub changes: Vec<codec_h26x::ParameterNal>,
    /// Additional decisions beyond the per-PES tracing limit.
    pub omitted: codec_h26x::ParameterOmissions,
    /// Standalone PES, or the parameter-bearing prefix of a picture that
    /// could be suppressed before delivery. No media payload is retained.
    pub packets: Vec<(u64, TapUnitId)>,
    pub payload_slices: Vec<mpegts_formats::PacketSliceRef>,
}

#[cfg(feature = "mpegts-lineage")]
impl TapVideoPes {
    pub fn retained_records(&self) -> usize {
        1 + self.changes.len() + self.packets.len() + self.payload_slices.len()
    }

    pub fn decision_count(&self) -> usize {
        self.changes.len().saturating_add(self.omitted.count())
    }
}

#[cfg(feature = "mpegts-lineage")]
impl std::fmt::Debug for TapVideoSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TapVideoSource")
            .field("pid", &self.pid)
            .field("packet_seq", &self.packet_seq)
            .field("pending", &self.pending.len())
            .field("omitted", &self.omitted)
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "mpegts-lineage")]
impl TapVideoSource {
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + self.pending.capacity() * size_of::<TapVideoPes>()
            + self
                .pending
                .iter()
                .chain(&self.sample)
                .map(|pes| {
                    pes.changes.capacity() * size_of::<codec_h26x::ParameterNal>()
                        + pes.packets.capacity() * size_of::<(u64, TapUnitId)>()
                        + pes.payload_slices.capacity()
                            * size_of::<mpegts_formats::PacketSliceRef>()
                })
                .sum::<usize>()
    }

    pub fn retained_records(&self) -> usize {
        self.pending
            .iter()
            .chain(&self.sample)
            .map(TapVideoPes::retained_records)
            .sum()
    }
}

/// Original demux packet numbers correspond one-to-one with FrameLineage::units.
/// The slices address the 188-byte TS packets inside any outer stride.
#[cfg(feature = "mpegts-lineage")]
#[derive(Clone, PartialEq, Eq)]
pub struct TapVvcSource {
    /// Logical base PID shared by all temporal subsets.
    pub pid: u16,
    /// Actual PID of the PES packets contributing to this picture.
    pub physical_pid: u16,
    /// The adapter's selected configuration, independent of the manifest clock.
    pub config_generation: u64,
    /// Manifest clock epoch for HLS, absent for a raw TS stream.
    pub discontinuity_sequence: Option<u64>,
    /// A complete recovery picture, after discarding earlier damaged data.
    pub after_discontinuity: bool,
    pub pts_ticks_rel: u64,
    pub dts_ticks_rel: u64,
    pub packet_seqs: Vec<u64>,
    pub framed_slices: Vec<mpegts_formats::PacketSliceRef>,
    pub source: mpegts_formats::VvcAccessUnitSource,
}

#[cfg(feature = "mpegts-lineage")]
impl std::fmt::Debug for TapVvcSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TapVvcSource")
            .field("pid", &self.pid)
            .field("physical_pid", &self.physical_pid)
            .field("config_generation", &self.config_generation)
            .field("packets", &self.packet_seqs.len())
            .field("pes", &self.source.pes.len())
            .field("nals", &self.source.nals.len())
            .finish_non_exhaustive()
    }
}

#[cfg(feature = "mpegts-lineage")]
impl TapVvcSource {
    pub fn retained_bytes(&self) -> usize {
        use mpegts_formats::{PacketSliceRef, VvcNalSource, VvcPesSource};
        size_of::<Self>()
            + self.packet_seqs.capacity() * size_of::<u64>()
            + self.framed_slices.capacity() * size_of::<PacketSliceRef>()
            + self.source.nals.capacity() * size_of::<VvcNalSource>()
            + self.source.pes.capacity() * size_of::<VvcPesSource>()
            + self
                .source
                .pes
                .iter()
                .map(|pes| {
                    pes.header_slices.capacity() * size_of::<PacketSliceRef>()
                        + pes.header.extra_optional_fields.len()
                })
                .sum::<usize>()
    }
}

/// Tier 4: Transport-level QoS & assembled `MediaFrame` lineage correlation events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TapQosEvent {
    /// Published only after the receiving track has been installed.
    RtpTrackConfigured(TapRtpTrackConfig),
    /// A forward jump between admitted inputs, not a claim of permanent loss.
    SequenceGap {
        source: TapRtpSource,
        expected_seq: u16,
        actual_seq: u16,
    },
    RtpAdmission {
        source: TapRtpSource,
        seq: u16,
        decision: TapRtpAdmission,
    },
    Feedback {
        kind: &'static str,
        direction: TapDir,
        detail: String,
    },
    /// RFC 4588 decapsulation succeeded. The loss detector and the reorder
    /// window can disagree, and neither is a receipt from a media sink.
    RtxRecovered {
        source: TapRtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
        repaired_gap: bool,
    },
    RtxSkipped {
        source: TapRtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        reason: TapRtxSkip,
    },
    /// Session-local identity carried by the delivered frame. Some frames
    /// (for example telephone events) have no corresponding lineage event.
    FrameDelivery {
        frame_seq: u64,
        /// One-based start_send success count in this driver. A replay
        /// retains its frame_seq but acquires a new submission number.
        /// Offers and failed submissions have no number.
        submission: Option<u64>,
        step: TapDeliveryStep,
    },
    /// A local queue decision, including the actual input or timer that
    /// caused it. This never stands in for a submission or flush receipt.
    #[cfg(feature = "media-lineage")]
    LiveQueue(media_core::delivery::LiveQueueDecision),
    FrameLineage {
        frame_seq: u64,
        #[cfg(feature = "media-lineage")]
        source: Option<TapFrameSource>,
        units: SmallVec<[TapUnitId; 4]>,
        missing_fragments: u16,
        is_keyframe: bool,
    },
}

/// Unified timestamped diagnostic event emitted through [`WireTap`].
#[derive(Debug, Clone, PartialEq)]
pub enum TapEvent {
    Handshake(TapHandshakeEvent),
    Signaling(TapSignalingEvent),
    TransportUnit {
        id: TapUnitId,
        direction: TapDir,
        kind: TapTransportKind,
        payload: Bytes,
    },
    Qos(TapQosEvent),
}

/// Zero-cost monomorphized wire tap hook.
pub trait WireTap: Send + 'static {
    /// Compile-time switch allowing `if T::ENABLED` blocks to be completely eliminated for [`NoopTap`].
    const ENABLED: bool = false;

    /// Opt into raw response body framing on the native HTTP/1 backend.
    const HTTP_BODY: bool = false;

    /// Multi-session recorders return the same [`Arc`] on each attachment.
    /// Clones and forwarding taps share that source. Recorders with a separate
    /// session key per client can keep the default local counters.
    /// Called at setup, never for individual packets or frames.
    fn capture_ids(&self) -> Option<Arc<TapCaptureIds>> {
        None
    }

    /// Whether sensitive cryptographic keying material (e.g. DTLS-SRTP keys) should be exported.
    #[inline(always)]
    fn wants_keylog(&self) -> bool {
        false
    }

    #[inline(always)]
    fn on_event(&mut self, _now: Instant, _event: TapEvent) {}

    /// Best-effort terminal observation from a driver's destructor. Never wait
    /// for a lock or capacity, do I/O, or call an untrusted callback here.
    /// Opt in explicitly: ordinary `on_event` implementations may block.
    /// A missing receipt leaves the outcome of the submission unknown.
    #[inline(always)]
    fn try_on_flush_cancelled(&mut self, _now: Instant, _frame_seq: u64, _submission: u64) {}

    /// Select the response for subsequent HTTP and demux callbacks. Transport
    /// unit IDs and frame sequences remain global to the session.
    #[inline(always)]
    fn on_http_lane(&mut self, _lane: HttpResponseLane) {}

    #[inline(always)]
    fn on_http_body(&mut self, _now: Instant, _kind: HttpBodyKind, _raw: Bytes) {}

    /// Called after accepting the final response header and before reading
    /// media. The range addresses dechunked body bytes fed to the demuxer.
    #[inline(always)]
    fn on_http_media(&mut self, _range: std::ops::Range<usize>) {}

    /// A complete protocol document accepted by the segmented reader.
    #[inline(always)]
    fn on_manifest(&mut self, _now: Instant, _kind: ManifestKind, _body: Bytes) {}
}

/// Default zero-sized tap with zero runtime overhead.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTap;

impl WireTap for NoopTap {}

impl<T: WireTap> WireTap for Arc<Mutex<T>> {
    const ENABLED: bool = T::ENABLED;
    const HTTP_BODY: bool = T::HTTP_BODY;

    fn capture_ids(&self) -> Option<Arc<TapCaptureIds>> {
        self.lock().ok()?.capture_ids()
    }

    #[inline]
    fn on_http_lane(&mut self, lane: HttpResponseLane) {
        if T::ENABLED
            && let Ok(mut guard) = self.lock()
        {
            guard.on_http_lane(lane);
        }
    }

    #[inline]
    fn wants_keylog(&self) -> bool {
        if !T::ENABLED {
            return false;
        }
        self.lock().is_ok_and(|g| g.wants_keylog())
    }

    #[inline]
    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if T::ENABLED
            && let Ok(mut guard) = self.lock()
        {
            guard.on_event(now, event);
        }
    }

    #[inline]
    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        if T::ENABLED
            && let Ok(mut guard) = self.try_lock()
        {
            // Catch inside each guard so a failing observer cannot poison
            // even the innermost shared tap during teardown.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                guard.try_on_flush_cancelled(now, frame_seq, submission);
            }));
        }
    }

    #[inline]
    fn on_http_media(&mut self, range: std::ops::Range<usize>) {
        if T::ENABLED
            && T::HTTP_BODY
            && let Ok(mut guard) = self.lock()
        {
            guard.on_http_media(range);
        }
    }

    #[inline]
    fn on_manifest(&mut self, now: Instant, kind: ManifestKind, body: Bytes) {
        if T::ENABLED
            && let Ok(mut guard) = self.lock()
        {
            guard.on_manifest(now, kind, body);
        }
    }

    #[inline]
    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if T::ENABLED
            && T::HTTP_BODY
            && let Ok(mut guard) = self.lock()
        {
            guard.on_http_body(now, kind, raw);
        }
    }
}

/// Shared in-memory event collector for unit and integration tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default, Clone)]
pub struct MemoryTap {
    events: Arc<Mutex<Vec<(Instant, TapEvent)>>>,
    ids: Arc<TapCaptureIds>,
    export_keylog: bool,
}

#[cfg(any(test, feature = "test-support"))]
impl MemoryTap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_keylog(mut self, export_keylog: bool) -> Self {
        self.export_keylog = export_keylog;
        self
    }

    pub fn snapshot(&self) -> Vec<(Instant, TapEvent)> {
        self.events
            .lock()
            .expect("MemoryTap mutex poisoned")
            .clone()
    }

    pub fn len(&self) -> usize {
        self.events.lock().expect("MemoryTap mutex poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(any(test, feature = "test-support"))]
impl WireTap for MemoryTap {
    const ENABLED: bool = true;

    fn capture_ids(&self) -> Option<Arc<TapCaptureIds>> {
        Some(self.ids.clone())
    }

    #[inline]
    fn wants_keylog(&self) -> bool {
        self.export_keylog
    }

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        self.events
            .lock()
            .expect("MemoryTap mutex poisoned")
            .push((now, event));
    }

    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        if let Ok(mut events) = self.events.try_lock() {
            events.push((now, TapEvent::flush_cancelled(frame_seq, submission)));
        }
    }
}

/// A single producer is deliberate. Extra senders would each reserve an extra
/// slot in futures mpsc, breaking the advertised count bound.
pub struct BoundedTap {
    tx: futures_mpsc::Sender<(Instant, TapEvent)>,
    ids: Arc<TapCaptureIds>,
    remaining: usize,
    truncated: Arc<std::sync::atomic::AtomicBool>,
    keylog: bool,
}

pub struct TapReceiver {
    rx: futures_mpsc::Receiver<(Instant, TapEvent)>,
    truncated: Arc<std::sync::atomic::AtomicBool>,
}

impl TapReceiver {
    pub async fn recv(&mut self) -> Option<(Instant, TapEvent)> {
        use futures::StreamExt;
        self.rx.next().await
    }
    /// After EOF this identifies a prefix that stopped at the first rejected unit.
    pub fn truncated(&self) -> bool {
        self.truncated.load(std::sync::atomic::Ordering::Acquire)
    }
}

impl BoundedTap {
    pub fn capture(events: std::num::NonZeroUsize, byte_budget: usize) -> (Self, TapReceiver) {
        let (tx, rx) = futures_mpsc::channel(events.get() - 1);
        let truncated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        (
            Self {
                tx,
                ids: Arc::default(),
                remaining: byte_budget,
                truncated: truncated.clone(),
                keylog: false,
            },
            TapReceiver { rx, truncated },
        )
    }
    pub fn with_keylog(mut self) -> Self {
        self.keylog = true;
        self
    }
}

impl TapEvent {
    pub fn flush_cancelled(frame_seq: u64, submission: u64) -> Self {
        Self::Qos(TapQosEvent::FrameDelivery {
            frame_seq,
            submission: Some(submission),
            step: TapDeliveryStep::FlushCancelled,
        })
    }

    fn retained_size(&self) -> usize {
        use TapHandshakeEvent as H;
        use TapSignalingEvent as S;
        use TapTransportKind as K;
        let dynamic = match self {
            Self::TransportUnit { payload, kind, .. } => {
                payload.len()
                    + match kind {
                        K::RtmpChunk { raw_header, .. } => raw_header.len(),
                        K::MoqObject { loc_header, .. } => loc_header.len(),
                        _ => 0,
                    }
            }
            Self::Handshake(h) => match h {
                H::TcpConnected { .. } => 0,
                H::TlsEstablished {
                    alpn,
                    peer_certs_der,
                    ..
                } => {
                    alpn.as_ref().map_or(0, Vec::len)
                        + peer_certs_der
                            .iter()
                            .map(|c| c.len() + size_of::<Bytes>())
                            .sum::<usize>()
                }
                H::StunTransaction { raw, .. } | H::RtmpHandshake { raw, .. } => raw.len(),
                H::TurnLifecycle { detail, .. } => detail.len(),
                H::IcePairCheck {
                    local_cand,
                    remote_cand,
                    ..
                } => local_cand.len() + remote_cand.len(),
                H::DtlsEstablished {
                    srtp_profile,
                    peer_fingerprint,
                    srtp_keying_material,
                    ..
                } => {
                    srtp_profile.len()
                        + peer_fingerprint.len()
                        + srtp_keying_material.as_ref().map_or(0, Vec::len)
                }
                H::QuicEstablished { alpn, .. } => alpn.len(),
                H::SrtEstablished { .. } => 0,
            },
            Self::Signaling(sig) => match sig {
                S::SipControl { .. } => 0,
                S::HttpRawHead { raw_head, .. } => raw_head.len(),
                S::Sdp { sdp_text, .. } => sdp_text.len(),
                S::RtspControl {
                    summary, raw_bytes, ..
                } => summary.len() + raw_bytes.len(),
                S::RtmpAmfCommand {
                    name, raw_payload, ..
                } => name.len() + raw_payload.len(),
                S::MoqtControl { raw_bytes, .. } => raw_bytes.len(),
                S::MsfCatalog {
                    namespace,
                    raw_json,
                    ..
                } => namespace.len() + raw_json.len(),
            },
            Self::Qos(q) => match q {
                TapQosEvent::FrameLineage {
                    units,
                    #[cfg(feature = "media-lineage")]
                    source,
                    ..
                } => {
                    // A synthesized configuration can carry the same spilled
                    // packet list as the picture, without its separate source.
                    let slots = if units.spilled() {
                        units.capacity()
                    } else {
                        units.len()
                    };
                    let bytes = slots * size_of::<TapUnitId>();
                    #[cfg(feature = "media-lineage")]
                    let bytes = match source {
                        #[cfg(feature = "rtp-lineage")]
                        Some(TapFrameSource::RtpVideo(video)) => {
                            bytes.saturating_add(video.retained_bytes())
                        }
                        #[cfg(feature = "mpegts-lineage")]
                        Some(TapFrameSource::MpegTsVideo(video)) => {
                            bytes.saturating_add(video.retained_bytes())
                        }
                        #[cfg(feature = "mpegts-lineage")]
                        Some(TapFrameSource::MpegTsVvc(vvc)) => {
                            bytes.saturating_add(vvc.retained_bytes())
                        }
                        _ => bytes,
                    };
                    bytes
                }
                TapQosEvent::Feedback { detail, .. } => detail.len(),
                _ => 0,
            },
        };
        dynamic.saturating_add(size_of::<(Instant, TapEvent)>())
    }
}

impl WireTap for BoundedTap {
    const ENABLED: bool = true;
    fn capture_ids(&self) -> Option<Arc<TapCaptureIds>> {
        Some(self.ids.clone())
    }
    fn wants_keylog(&self) -> bool {
        self.keylog
    }
    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        self.on_event(now, TapEvent::flush_cancelled(frame_seq, submission));
    }

    fn on_event(&mut self, now: Instant, mut event: TapEvent) {
        if self.truncated.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if !self.keylog
            && let TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                srtp_keying_material,
                ..
            }) = &mut event
        {
            *srtp_keying_material = None;
        }
        let cost = event.retained_size();
        if cost > self.remaining || self.tx.try_send((now, event)).is_err() {
            self.truncated
                .store(true, std::sync::atomic::Ordering::Release);
            self.tx.close_channel();
        } else {
            self.remaining -= cost;
        }
    }
}

#[cfg(test)]
#[test]
fn capture_scopes_share_only_their_own_unit_and_frame_cursors() {
    fn interleave(tap: impl WireTap) {
        let shared = Arc::new(Mutex::new(tap));
        let mut first = TapSequencer::for_tap(&shared);
        let mut second = TapSequencer::new();
        second.bind(&shared.clone());
        assert_eq!(first.next_unit_id(), TapUnitId(0));
        assert_eq!(second.next_unit_id(), TapUnitId(1));
        assert_eq!(first.next_unit_id(), TapUnitId(2));
        assert_eq!(second.next_frame_seq(), 0);
        assert_eq!(first.frame_cursor(), 1);
        assert_eq!(first.next_frame_seq(), 1);
        assert_eq!(second.frame_cursor(), 2);
    }
    interleave(MemoryTap::new());
    interleave(BoundedTap::capture(std::num::NonZeroUsize::MIN, usize::MAX).0);

    struct Disabled;
    impl WireTap for Disabled {
        fn capture_ids(&self) -> Option<Arc<TapCaptureIds>> {
            panic!("a disabled tap must not be queried");
        }
    }
    let mut local = TapSequencer::new();
    local.bind(&Disabled);
    assert!(local.capture.is_none());
    assert_eq!(local.next_unit_id(), TapUnitId(0));
    assert_eq!(local.next_frame_seq(), 0);
    local.bind(&NoopTap);
    assert_eq!(local.next_unit_id(), TapUnitId(1));
    assert_eq!(local.next_frame_seq(), 1);
}

#[cfg(test)]
#[test]
fn cancelled_flush_obeys_the_bounded_tap_prefix() {
    let now = Instant::now();
    let (mut tap, mut rx) = BoundedTap::capture(std::num::NonZeroUsize::MIN, usize::MAX);
    tap.try_on_flush_cancelled(now, 12, 1);
    tap.try_on_flush_cancelled(now, 12, 2);
    assert!(rx.truncated());
    assert_eq!(
        futures::executor::block_on(rx.recv()),
        Some((now, TapEvent::flush_cancelled(12, 1)))
    );
    assert!(futures::executor::block_on(rx.recv()).is_none());
}

#[cfg(test)]
#[test]
fn bounded_capture_preserves_prefix_and_gates_key_material() {
    let event = TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
        protocol_version: "DTLS 1.2",
        srtp_profile: "profile".into(),
        peer_fingerprint: "peer".into(),
        peer_cert_len: None,
        srtp_keying_material: Some(vec![1, 2, 3]),
    });
    let (mut tap, mut rx) =
        BoundedTap::capture(std::num::NonZeroUsize::new(1).unwrap(), usize::MAX);
    assert!(!tap.wants_keylog());
    for _ in 0..3 {
        tap.on_event(Instant::now(), event.clone());
    }
    assert!(rx.truncated());
    let (.., captured) = futures::executor::block_on(rx.recv()).unwrap();
    assert!(matches!(
        captured,
        TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
            srtp_keying_material: None,
            ..
        })
    ));
    assert!(futures::executor::block_on(rx.recv()).is_none());
    let (tap, mut rx) = BoundedTap::capture(
        std::num::NonZeroUsize::new(4).unwrap(),
        event.retained_size(),
    );
    let mut tap = tap.with_keylog();
    tap.on_event(Instant::now(), event.clone());
    assert_eq!(futures::executor::block_on(rx.recv()).unwrap().1, event);
    tap.on_event(Instant::now(), event);
    assert!(rx.truncated());
}

#[cfg(test)]
#[test]
fn bounded_capture_charges_spilled_lineage_even_for_synthesized_configs() {
    for (reserve, count, charged) in [(0, 3, 3), (32, 5, 32)] {
        let cost = size_of::<(Instant, TapEvent)>() + charged * size_of::<TapUnitId>();
        for (budget, accepted) in [(cost - 1, false), (cost, true)] {
            let mut units = SmallVec::with_capacity(reserve);
            units.extend((0..count).map(TapUnitId));
            let event = TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq: 1,
                #[cfg(feature = "mpegts-lineage")]
                source: Some(TapFrameSource::MpegTsVvcConfig {
                    pid: 0x100,
                    physical_pid: 0x102,
                    config_generation: 3,
                    discontinuity_sequence: Some(1),
                    after_discontinuity: false,
                }),
                #[cfg(all(feature = "media-lineage", not(feature = "mpegts-lineage")))]
                source: None,
                units,
                missing_fragments: 0,
                is_keyframe: true,
            });
            let (mut tap, mut rx) = BoundedTap::capture(std::num::NonZeroUsize::MIN, budget);
            tap.on_event(Instant::now(), event);
            drop(tap);
            assert_eq!(
                rx.truncated(),
                !accepted,
                "reserve={reserve} budget={budget}"
            );
            assert_eq!(futures::executor::block_on(rx.recv()).is_some(), accepted);
        }
    }
}

#[cfg(all(test, feature = "rtp-lineage"))]
#[test]
fn bounded_capture_charges_rtp_parameter_fragments_and_record_capacity() {
    use codec_h26x::{
        ParameterCommit, ParameterEffect, ParameterKey, ParameterKind, ParameterPhase,
    };
    for accepted in [false, true] {
        let mut units = SmallVec::with_capacity(5);
        units.extend([TapUnitId(5), TapUnitId(8), TapUnitId(7)]);
        let mut parameters = Vec::with_capacity(6);
        let mut changes = Vec::with_capacity(3);
        let mut prior = SmallVec::with_capacity(4);
        prior.extend([TapUnitId(1), TapUnitId(2)]);
        let cost = size_of::<(Instant, TapEvent)>()
            + size_of::<TapRtpVideoSource>()
            + parameters.capacity() * size_of::<(usize, TapRtpParameter)>()
            + changes.capacity() * size_of::<ParameterCommit<TapRtpParameter>>()
            + (units.capacity() + prior.capacity()) * size_of::<TapUnitId>();
        changes.push(ParameterCommit {
            effect: ParameterEffect::Installed(ParameterKey::new(ParameterKind::Sps, 0)),
            phase: ParameterPhase::Prefix,
            version: 1,
            source: TapRtpParameter::Packets {
                packet_nal: 0,
                units: prior,
                incomplete: false,
            },
            sample_ordinal: None,
            config_ordinal: None,
        });
        parameters.push((
            0,
            TapRtpParameter::Packets {
                packet_nal: 0,
                units,
                incomplete: false,
            },
        ));
        let source = TapRtpVideoSource {
            table: TapUnitId(5),
            epoch: 0,
            revision: 1,
            binding: 0,
            commits: 0..1,
            selected_after: None,
            changes,
            record: TapRtpVideoRecord::Configuration,
            parameters,
            omitted: false,
        };
        assert_eq!(source.retained_records(), 7);
        let event = TapEvent::Qos(TapQosEvent::FrameLineage {
            frame_seq: 1,
            source: Some(TapFrameSource::RtpVideo(Box::new(source))),
            units: SmallVec::new(),
            missing_fragments: 0,
            is_keyframe: false,
        });
        assert_eq!(event.retained_size(), cost);
        let (mut tap, mut rx) =
            BoundedTap::capture(std::num::NonZeroUsize::MIN, cost - usize::from(!accepted));
        tap.on_event(Instant::now(), event);
        drop(tap);
        assert_eq!(rx.truncated(), !accepted);
        assert_eq!(futures::executor::block_on(rx.recv()).is_some(), accepted);
    }
}

#[cfg(all(test, feature = "mpegts-lineage"))]
#[test]
fn bounded_capture_charges_video_decisions_and_standalone_packet_maps() {
    use codec_h26x::{ParameterEffect, ParameterKind, ParameterNal};
    use mpegts_formats::PacketSliceRef;

    let entry = |packet_seq| TapVideoPes {
        packet_seq,
        previous_update: None,
        discontinuity_sequence: None,
        after_discontinuity: false,
        configuration: false,
        changes: vec![ParameterNal {
            ordinal: 0,
            range: 4..12,
            effect: ParameterEffect::Ignored(ParameterKind::Sps),
        }],
        omitted: Default::default(),
        packets: Vec::new(),
        payload_slices: Vec::new(),
    };
    let mut pending = entry(1);
    pending.packets = vec![(1, TapUnitId(3))];
    pending.payload_slices = vec![PacketSliceRef {
        packet_seq: 1,
        byte_range: 176..188,
    }];
    let source = TapVideoSource {
        pid: 0x100,
        discontinuity_sequence: None,
        first_packet: 1,
        table_unit: Some(TapUnitId(3)),
        packet_seq: 2,
        previous_picture: None,
        missing_packets: 0,
        pending: vec![pending],
        sample: Some(entry(2)),
        omitted: 0,
    };
    assert_eq!(source.retained_records(), 6);
    let event = TapEvent::Qos(TapQosEvent::FrameLineage {
        frame_seq: 1,
        units: SmallVec::from_slice(&[TapUnitId(4)]),
        source: Some(TapFrameSource::MpegTsVideo(Box::new(source))),
        missing_fragments: 0,
        is_keyframe: true,
    });
    let cost = size_of::<(Instant, TapEvent)>()
        + size_of::<TapUnitId>()
        + size_of::<TapVideoSource>()
        + size_of::<TapVideoPes>()
        + 2 * size_of::<ParameterNal>()
        + size_of::<(u64, TapUnitId)>()
        + size_of::<PacketSliceRef>();
    assert_eq!(event.retained_size(), cost);
    let (mut tap, rx) = BoundedTap::capture(std::num::NonZeroUsize::MIN, cost - 1);
    tap.on_event(Instant::now(), event);
    assert!(rx.truncated());
}

pub const MAX_HTTP_HEAD_BYTES: usize = 64 * 1024;

/// Incremental `\r\n\r\n` HTTP raw header sniffer used by `TapHttpHeadIo` to capture exact wire
/// header casing and formatting before `hyper` normalizes header names to lowercase.
#[derive(Debug, Default)]
struct HttpHeadSniffer {
    buf: BytesMut,
    done: bool,
}

impl HttpHeadSniffer {
    fn feed(&mut self, bytes: &[u8]) -> Option<Bytes> {
        if self.done || bytes.is_empty() {
            return None;
        }
        let max_take = bytes
            .len()
            .min(MAX_HTTP_HEAD_BYTES.saturating_sub(self.buf.len()));
        self.buf.extend_from_slice(&bytes[..max_take]);
        if let Some(pos) = find_crlf_crlf(&self.buf) {
            self.done = true;
            let raw = self.buf.split_to(pos + 4).freeze();
            self.buf.clear();
            return Some(raw);
        }
        if self.buf.len() >= MAX_HTTP_HEAD_BYTES {
            self.done = true;
            self.buf.clear();
        }
        None
    }

    fn reset(&mut self) {
        self.buf.clear();
        self.done = false;
    }
}

#[inline]
pub fn find_crlf_crlf(haystack: &[u8]) -> Option<usize> {
    haystack.windows(4).position(|w| w == b"\r\n\r\n")
}

#[inline]
pub fn parse_status_code_from_raw_head(raw_head: &[u8]) -> Option<u16> {
    let first_line_end = raw_head.windows(2).position(|w| w == b"\r\n")?;
    let line = std::str::from_utf8(&raw_head[..first_line_end]).ok()?;
    let mut parts = line.split_whitespace();
    let proto = parts.next()?;
    if !proto.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

/// Zero-cost `AsyncRead + AsyncWrite` wrapper that sniffs verbatim HTTP request/response header
/// blocks (`..=\r\n\r\n`) on the wire when `T::ENABLED` is `true` and compiles to a pure
/// passthrough when `T = NoopTap`.
pub struct TapHttpHeadIo<S, T: WireTap> {
    inner: S,
    tap: Arc<Mutex<T>>,
    tx_sniffer: HttpHeadSniffer,
    rx_sniffer: HttpHeadSniffer,
}

impl<S, T: WireTap> TapHttpHeadIo<S, T> {
    pub fn new(inner: S, tap: Arc<Mutex<T>>) -> Self {
        Self {
            inner,
            tap,
            tx_sniffer: HttpHeadSniffer::default(),
            rx_sniffer: HttpHeadSniffer::default(),
        }
    }

    /// Re-arm sniffers before issuing a subsequent request on a Keep-Alive connection.
    pub fn prepare_next_exchange(&mut self) {
        if T::ENABLED {
            self.tx_sniffer.reset();
            self.rx_sniffer.reset();
        }
    }

    pub fn into_inner(self) -> (S, Arc<Mutex<T>>) {
        (self.inner, self.tap)
    }
}

impl<S: AsyncRead + Unpin, T: WireTap> AsyncRead for TapHttpHeadIo<S, T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if T::ENABLED && matches!(&res, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            let newly_read = &buf.filled()[before..];
            if let Some(raw_head) = self.rx_sniffer.feed(newly_read) {
                let status_code = parse_status_code_from_raw_head(&raw_head);
                if let Ok(mut guard) = self.tap.lock() {
                    guard.on_event(
                        Instant::now(),
                        TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                            direction: TapDir::Rx,
                            status_code,
                            raw_head,
                        }),
                    );
                }
            }
        }
        res
    }
}

impl<S: AsyncWrite + Unpin, T: WireTap> AsyncWrite for TapHttpHeadIo<S, T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if T::ENABLED
            && let Poll::Ready(Ok(n)) = &res
            && *n > 0
            && let Some(raw_head) = self.tx_sniffer.feed(&buf[..*n])
            && let Ok(mut guard) = self.tap.lock()
        {
            guard.on_event(
                Instant::now(),
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Tx,
                    status_code: None,
                    raw_head,
                }),
            );
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
