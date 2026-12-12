use std::ops::Range;

use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;

use crate::{
    detect::InputFormat,
    doctor::DiagnosticSeverity,
    model::{
        AnalysisSession, CodecKind, DiagnosticId, FrameId, FrameKind, InspectTarget, PacketId,
        SignalingId, SubUnitId, SubUnitKind, TrackId,
    },
};

/// Unified selection anchor across Timeline, Multi-View List, Stage, and Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntityAnchor {
    ContainerHeader,
    TrackConfig(TrackId),
    Packet(PacketId),
    Frame(FrameId),
    SubUnit(SubUnitId),
    Signaling(SignalingId),
    Issue(DiagnosticId),
}

/// Semantic layer depth within a cross-layer lineage chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayerRole {
    Container,
    Transport,
    Frame,
    CodecConfig,
    CodecUnit,
    Signaling,
}

impl LayerRole {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Container => "Container",
            Self::Transport => "Transport",
            Self::Frame => "Frame",
            Self::CodecConfig => "Config",
            Self::CodecUnit => "CodecUnit",
            Self::Signaling => "Signaling",
        }
    }
}

/// Backing byte region for an inspected node, carrying both outer enclosing frame/packet
/// boundaries and the active layer range inside the session's byte source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ByteBacking {
    StreamSlice {
        outer_range: Range<usize>,
        layer_range: Range<usize>,
    },
    Reassembled {
        bytes: Bytes,
        source_ranges: Vec<Range<usize>>,
    },
}

/// How Zone 4 should present the inspected payload by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PayloadKind {
    Binary,
    EbspNal,
    TextUtf8,
}

impl PayloadKind {
    pub const fn for_target(target: InspectTarget) -> Self {
        match target {
            InspectTarget::H264Nalu
            | InspectTarget::H264Sps
            | InspectTarget::H264Pps
            | InspectTarget::HevcNalu => Self::EbspNal,
            InspectTarget::RtspRequest
            | InspectTarget::RtspResponse
            | InspectTarget::SdpSession => Self::TextUtf8,
            _ => Self::Binary,
        }
    }
}

/// Concrete inspectable item inside a [`LineageSlot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageNode {
    pub label: String,
    pub badge: String,
    pub role: LayerRole,
    pub byte_range: Range<usize>,
    pub backing: ByteBacking,
    pub target: InspectTarget,
    pub payload_kind: PayloadKind,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
    pub sub_unit_id: Option<SubUnitId>,
}

/// A single depth level in [`LineageStack`] holding 1..=N sibling nodes (e.g., all RTP packets
/// or all NALUs belonging to the same frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageSlot {
    pub role: LayerRole,
    pub active_idx: usize,
    pub siblings: Vec<LineageNode>,
}

impl LineageSlot {
    #[inline]
    pub fn active_node(&self) -> Option<&LineageNode> {
        self.siblings.get(self.active_idx)
    }

    pub fn step_sibling(&mut self, delta: isize) {
        if self.siblings.is_empty() {
            return;
        }
        let len = self.siblings.len() as isize;
        let next = (self.active_idx as isize + delta).rem_euclid(len) as usize;
        self.active_idx = next;
    }
}

/// Ordered outer-to-inner lineage chain with 1:N sibling switching and role preference memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineageStack {
    pub slots: Vec<LineageSlot>,
    pub active_slot: usize,
}

impl LineageStack {
    #[inline]
    pub fn active_node(&self) -> Option<&LineageNode> {
        self.slots
            .get(self.active_slot)
            .and_then(|s| s.active_node())
    }

    pub fn select_slot(&mut self, slot_idx: usize) {
        if slot_idx < self.slots.len() {
            self.active_slot = slot_idx;
        }
    }

    pub fn step_sibling(&mut self, slot_idx: usize, delta: isize) {
        if let Some(slot) = self.slots.get_mut(slot_idx) {
            slot.step_sibling(delta);
            self.active_slot = slot_idx;
        }
    }

    pub fn select_preferred_role(&mut self, preferred: LayerRole) {
        if self.slots.is_empty() {
            self.active_slot = 0;
            return;
        }
        if let Some(pos) = self.slots.iter().position(|s| s.role == preferred) {
            self.active_slot = pos;
            return;
        }
        // Equivalent coarse mappings across container/frame/codec boundaries
        let fallback_pos = match preferred {
            LayerRole::CodecUnit | LayerRole::CodecConfig => self.slots.iter().rposition(|s| {
                matches!(
                    s.role,
                    LayerRole::CodecUnit | LayerRole::CodecConfig | LayerRole::Signaling
                )
            }),
            LayerRole::Container | LayerRole::Transport | LayerRole::Frame => {
                self.slots.iter().position(|s| {
                    matches!(
                        s.role,
                        LayerRole::Frame | LayerRole::Transport | LayerRole::Container
                    )
                })
            }
            LayerRole::Signaling => self
                .slots
                .iter()
                .position(|s| s.role == LayerRole::Signaling),
        };
        self.active_slot = fallback_pos.unwrap_or_else(|| self.slots.len().saturating_sub(1));
    }
}

/// Video lane bar in Zone 1 Timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoBarItem {
    pub frame_id: FrameId,
    pub index: usize,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub duration_ms: i64,
    pub byte_len: usize,
    pub kind: FrameKind,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub has_issue: bool,
}

/// Audio lane symmetric pulse item in Zone 1 Timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPulseItem {
    pub frame_id: FrameId,
    pub index: usize,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub duration_ms: i64,
    pub byte_len: usize,
    pub is_dtx: bool,
    pub is_corrupted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventPinKind {
    Config,
    Signaling,
    Script,
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPinItem {
    pub anchor: EntityAnchor,
    pub dts_ms: i64,
    pub label: String,
    pub kind: EventPinKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorPropagationBand {
    pub start_dts_ms: i64,
    pub end_dts_ms: i64,
    pub start_frame_idx: usize,
    pub end_frame_idx: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimelineCurves {
    pub delta_pts_ms: Vec<(i64, f32)>,
    pub cts_ms: Vec<(i64, f32)>,
    pub bitrate_kbps: Vec<(i64, f32)>,
}

/// Coarse visual/filter category for a unified chronological timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TimelineItemCategory {
    Video,
    Audio,
    Config,
    Signaling,
}

/// Unified chronological timeline element supporting both Codec Frame and Transport Packet
/// dimensions on a single shared axis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineItem {
    pub anchor: EntityAnchor,
    pub index: usize,
    pub timestamp_us: i64,
    pub duration_us: i64,
    pub byte_len: usize,
    pub category: TimelineItemCategory,
    pub is_keyframe: bool,
    pub is_dtx: bool,
    pub is_corrupted: bool,
    pub is_error_propagated: bool,
    pub has_issue: bool,
    pub label: String,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub track_id: Option<TrackId>,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
}

/// Complete multi-lane projection for Zone 1 Timeline.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TimelineModel {
    pub time_span_ms: Range<i64>,
    pub max_video_bytes: usize,
    pub max_audio_bytes: usize,
    pub video_lane: Vec<VideoBarItem>,
    pub audio_lane: Vec<AudioPulseItem>,
    pub event_markers: Vec<EventPinItem>,
    pub error_bands: Vec<ErrorPropagationBand>,
    pub overlay_series: TimelineCurves,
    pub frame_items: Vec<TimelineItem>,
    pub packet_items: Vec<TimelineItem>,
    pub max_frame_bytes: usize,
    pub max_packet_bytes: usize,
    pub frame_span_us: Range<i64>,
    pub packet_span_us: Range<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryRow {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummarySection {
    pub title: String,
    pub rows: Vec<SummaryRow>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEnvelopeBar {
    pub frame_id: FrameId,
    pub dts_ms: i64,
    pub energy: f32,
    pub is_dtx: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioEnvelopeWindow {
    pub bars: Vec<AudioEnvelopeBar>,
    pub current_pos: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoMetaSummary {
    pub codec: String,
    pub kind_badge: &'static str,
    pub dimensions: Option<(u32, u32)>,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub cts_ms: i64,
    pub byte_len: usize,
    pub gop_index: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioMetaSummary {
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub dts_ms: i64,
    pub pts_ms: i64,
    pub duration_ms: Option<i64>,
    pub byte_len: usize,
    pub approx_kbps: Option<u32>,
    pub is_dtx: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalingDirection {
    ClientToServer,
    ServerToClient,
    LocalMeta,
    NetworkPacket,
}

impl SignalingDirection {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::ClientToServer => "Client → Server",
            Self::ServerToClient => "Server → Client",
            Self::LocalMeta => "Container Meta",
            Self::NetworkPacket => "Network / Control",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryPoint {
    pub label: String,
    pub value: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetrySeries {
    pub name: String,
    pub unit: String,
    pub points: Vec<TelemetryPoint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowStep {
    pub index: usize,
    pub timestamp_us: i64,
    pub protocol: String,
    pub from_state: Option<String>,
    pub to_state: String,
    pub detail: String,
}

/// Pure-data projection driving Zone 3 Stage presentation dispatch.
#[derive(Debug, Clone, PartialEq)]
pub enum StageDataKind {
    Video {
        frame_id: FrameId,
        meta: VideoMetaSummary,
    },
    Audio {
        frame_id: FrameId,
        params: AudioMetaSummary,
        av_offset_ms: Option<i64>,
        envelope_window: AudioEnvelopeWindow,
    },
    Config {
        title: String,
        subtitle: String,
        sections: Vec<SummarySection>,
        sub_units: Vec<(SubUnitId, String)>,
    },
    Signaling {
        direction: SignalingDirection,
        protocol: String,
        headline: String,
        sections: Vec<SummarySection>,
        raw_preview: Option<String>,
    },
    Telemetry {
        title: String,
        subtitle: String,
        sections: Vec<SummarySection>,
        series: Vec<TelemetrySeries>,
    },
    Flow {
        title: String,
        subtitle: String,
        steps: Vec<FlowStep>,
    },
    Empty {
        hint: &'static str,
    },
}

impl AnalysisSession {
    /// Resolve any [`EntityAnchor`] into a full outer-to-inner [`LineageStack`] with 1:N siblings.
    pub fn resolve_lineage(&self, anchor: EntityAnchor) -> LineageStack {
        match anchor {
            EntityAnchor::ContainerHeader => self.resolve_container_header_lineage(),
            EntityAnchor::TrackConfig(tid) => {
                if let Some(cfg) = self
                    .frames
                    .iter()
                    .find(|f| f.track_id == tid && f.kind == FrameKind::Config)
                    .or_else(|| self.frames.iter().find(|f| f.track_id == tid))
                {
                    let mut stack = self.resolve_frame_lineage(cfg.id);
                    stack.select_preferred_role(LayerRole::CodecConfig);
                    stack
                } else {
                    self.resolve_container_header_lineage()
                }
            }
            EntityAnchor::Frame(fid) => self.resolve_frame_lineage(fid),
            EntityAnchor::SubUnit(su_id) => {
                let Some(sub) = self.sub_unit(su_id) else {
                    return LineageStack::default();
                };
                let mut stack = self.resolve_frame_lineage(sub.frame_id);
                for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                    if let Some(sib_idx) = slot
                        .siblings
                        .iter()
                        .position(|n| n.sub_unit_id == Some(su_id))
                    {
                        slot.active_idx = sib_idx;
                        stack.active_slot = slot_idx;
                        break;
                    }
                }
                stack
            }
            EntityAnchor::Packet(pkt_id) => {
                let Some(pkt) = self.packet(pkt_id) else {
                    return LineageStack::default();
                };
                if let Some(fid) = pkt.frame_id {
                    let mut stack = self.resolve_frame_lineage(fid);
                    for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                        if let Some(sib_idx) = slot
                            .siblings
                            .iter()
                            .position(|n| n.packet_id == Some(pkt_id))
                        {
                            slot.active_idx = sib_idx;
                            stack.active_slot = slot_idx;
                            return stack;
                        }
                    }
                    // Prepend standalone packet slot if frame didn't include packets
                    let pkt_node = make_packet_node(pkt, pkt.byte_range.clone());
                    stack.slots.insert(
                        0,
                        LineageSlot {
                            role: LayerRole::Transport,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        },
                    );
                    stack.active_slot = 0;
                    stack
                } else {
                    let pkt_node = make_packet_node(pkt, pkt.byte_range.clone());
                    LineageStack {
                        slots: vec![LineageSlot {
                            role: LayerRole::Transport,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        }],
                        active_slot: 0,
                    }
                }
            }
            EntityAnchor::Signaling(sig_id) => {
                let Some(sig) = self.signaling_event(sig_id) else {
                    return LineageStack::default();
                };
                let outer = sig.byte_range.clone();
                let mut slots = vec![LineageSlot {
                    role: LayerRole::Signaling,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: sig.summary.clone(),
                        badge: sig.protocol.clone(),
                        role: LayerRole::Signaling,
                        byte_range: outer.clone(),
                        backing: ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        target: sig.inspect_target,
                        payload_kind: PayloadKind::for_target(sig.inspect_target),
                        frame_id: sig.frame_id,
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                }];
                if let Some(fid) = sig.frame_id {
                    let sub_nodes: Vec<LineageNode> = self
                        .sub_units_of(fid)
                        .into_iter()
                        .filter(|s| s.byte_range != sig.byte_range)
                        .map(|sub| LineageNode {
                            label: sub.label.clone(),
                            badge: super_sub_badge(&sub.kind).to_owned(),
                            role: LayerRole::CodecUnit,
                            byte_range: sub.byte_range.clone(),
                            backing: ByteBacking::StreamSlice {
                                outer_range: outer.clone(),
                                layer_range: sub.byte_range.clone(),
                            },
                            target: sub.inspect_target,
                            payload_kind: PayloadKind::for_target(sub.inspect_target),
                            frame_id: Some(fid),
                            packet_id: None,
                            sub_unit_id: Some(sub.id),
                        })
                        .collect();
                    if !sub_nodes.is_empty() {
                        slots.push(LineageSlot {
                            role: LayerRole::CodecUnit,
                            active_idx: 0,
                            siblings: sub_nodes,
                        });
                    }
                }
                LineageStack {
                    slots,
                    active_slot: 0,
                }
            }
            EntityAnchor::Issue(diag_id) => {
                let Some(issue) = self.diagnostics.get(diag_id.0 as usize) else {
                    return LineageStack::default();
                };
                if let Some(pkt_id) = issue.packet_id {
                    self.resolve_lineage(EntityAnchor::Packet(pkt_id))
                } else if let Some(fid) = issue.frame_id {
                    self.resolve_lineage(EntityAnchor::Frame(fid))
                } else {
                    self.resolve_container_header_lineage()
                }
            }
        }
    }

    fn resolve_container_header_lineage(&self) -> LineageStack {
        let Some(range) = self.container_header_range.clone() else {
            return LineageStack::default();
        };
        let (target, badge, label) = match self.format {
            InputFormat::Flv => (
                InspectTarget::FlvHeader,
                "HDR".to_owned(),
                "FLV Header".to_owned(),
            ),
            other => (
                InspectTarget::RawBytes,
                other.short_label().to_owned(),
                format!("{} Header", other.short_label()),
            ),
        };
        LineageStack {
            slots: vec![LineageSlot {
                role: LayerRole::Container,
                active_idx: 0,
                siblings: vec![LineageNode {
                    label,
                    badge,
                    role: LayerRole::Container,
                    byte_range: range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: range.clone(),
                        layer_range: range,
                    },
                    target,
                    payload_kind: PayloadKind::for_target(target),
                    frame_id: None,
                    packet_id: None,
                    sub_unit_id: None,
                }],
            }],
            active_slot: 0,
        }
    }

    fn resolve_frame_lineage(&self, frame_id: FrameId) -> LineageStack {
        let Some(frame) = self.frame(frame_id) else {
            return LineageStack::default();
        };

        let outer = frame.byte_range.clone();
        let mut slots = Vec::new();

        // Slot 0: outer Container Frame or 1:N Transport Packets
        match self.format {
            InputFormat::Flv => {
                slots.push(LineageSlot {
                    role: LayerRole::Frame,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: format!("FLV Tag #{}", frame.index),
                        badge: "FLV".to_owned(),
                        role: LayerRole::Frame,
                        byte_range: outer.clone(),
                        backing: ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        target: InspectTarget::FlvTag,
                        payload_kind: PayloadKind::Binary,
                        frame_id: Some(frame_id),
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                });
            }
            InputFormat::Pcap | InputFormat::PcapNg => {
                let pkts = self.packets_of(frame_id);
                if !pkts.is_empty() {
                    let siblings: Vec<LineageNode> = pkts
                        .into_iter()
                        .map(|pkt| make_packet_node(pkt, outer.clone()))
                        .collect();
                    slots.push(LineageSlot {
                        role: LayerRole::Transport,
                        active_idx: 0,
                        siblings,
                    });
                } else {
                    slots.push(default_frame_slot(frame));
                }
            }
            _ => {
                slots.push(default_frame_slot(frame));
            }
        }

        // Slot 1: all 1:N inner codec/config/signaling sub-units
        let inner_subs: Vec<_> = self
            .sub_units_of(frame_id)
            .into_iter()
            .filter(|s| s.inspect_target != InspectTarget::FlvTag)
            .collect();
        if !inner_subs.is_empty() {
            let role = match frame.kind {
                FrameKind::Config => LayerRole::CodecConfig,
                FrameKind::Signaling | FrameKind::Script => LayerRole::Signaling,
                _ => LayerRole::CodecUnit,
            };
            let siblings = inner_subs
                .into_iter()
                .map(|sub| LineageNode {
                    label: sub.label.clone(),
                    badge: super_sub_badge(&sub.kind).to_owned(),
                    role,
                    byte_range: sub.byte_range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: outer.clone(),
                        layer_range: sub.byte_range.clone(),
                    },
                    target: sub.inspect_target,
                    payload_kind: PayloadKind::for_target(sub.inspect_target),
                    frame_id: Some(frame_id),
                    packet_id: None,
                    sub_unit_id: Some(sub.id),
                })
                .collect();
            slots.push(LineageSlot {
                role,
                active_idx: 0,
                siblings,
            });
        }

        let active_slot = slots.len().saturating_sub(1);
        LineageStack { slots, active_slot }
    }
}

fn make_packet_node(pkt: &crate::model::PacketRecord, outer: Range<usize>) -> LineageNode {
    let outer_range = if outer.is_empty() {
        pkt.byte_range.clone()
    } else {
        outer
    };
    LineageNode {
        label: format!("{} #{}", pkt.protocol, pkt.index),
        badge: pkt.protocol.clone(),
        role: LayerRole::Transport,
        byte_range: pkt.byte_range.clone(),
        backing: ByteBacking::StreamSlice {
            outer_range,
            layer_range: pkt.byte_range.clone(),
        },
        target: pkt.inspect_target,
        payload_kind: PayloadKind::for_target(pkt.inspect_target),
        frame_id: pkt.frame_id,
        packet_id: Some(pkt.id),
        sub_unit_id: None,
    }
}

fn default_frame_slot(frame: &crate::model::MediaFrame) -> LineageSlot {
    LineageSlot {
        role: LayerRole::Frame,
        active_idx: 0,
        siblings: vec![LineageNode {
            label: format!("Frame #{}", frame.index),
            badge: frame.codec.short_name().to_owned(),
            role: LayerRole::Frame,
            byte_range: frame.byte_range.clone(),
            backing: ByteBacking::StreamSlice {
                outer_range: frame.byte_range.clone(),
                layer_range: frame.byte_range.clone(),
            },
            target: InspectTarget::RawBytes,
            payload_kind: PayloadKind::Binary,
            frame_id: Some(frame.id),
            packet_id: None,
            sub_unit_id: None,
        }],
    }
}

/// Build the Zone 1 multi-lane [`TimelineModel`] for `session`.
pub fn build_timeline_model(session: &AnalysisSession) -> TimelineModel {
    let min_dts = session.frames.iter().map(|f| f.dts_ms).min().unwrap_or(0);
    let max_dts = session
        .frames
        .iter()
        .map(|f| f.dts_ms + f.duration_ms.unwrap_or(0))
        .max()
        .unwrap_or(min_dts);

    let mut model = TimelineModel {
        time_span_ms: min_dts..max_dts.max(min_dts + 1),
        ..Default::default()
    };

    let mut band_start: Option<(usize, i64)> = None;
    let mut prev_video_pts: Option<i64> = None;

    for (idx, frame) in session.frames.iter().enumerate() {
        let issues = session.issues_for_frame(frame.id);
        let has_issue = frame.is_corrupted || !issues.is_empty();
        let byte_len = frame.byte_range.len();

        let next_same_track_dts = session
            .frames
            .get(idx + 1..)
            .and_then(|rest| rest.iter().find(|f| f.track_id == frame.track_id))
            .map(|f| f.dts_ms);
        let inferred_dur = frame
            .duration_ms
            .or_else(|| next_same_track_dts.map(|n| (n - frame.dts_ms).max(1)))
            .unwrap_or(33)
            .max(1);

        match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => {
                model.max_video_bytes = model.max_video_bytes.max(byte_len);
                model.video_lane.push(VideoBarItem {
                    frame_id: frame.id,
                    index: frame.index,
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    cts_ms: frame.cts_ms,
                    duration_ms: inferred_dur,
                    byte_len,
                    kind: frame.kind,
                    is_corrupted: frame.is_corrupted,
                    is_error_propagated: frame.is_error_propagated,
                    has_issue,
                });

                if let Some(prev) = prev_video_pts {
                    model
                        .overlay_series
                        .delta_pts_ms
                        .push((frame.dts_ms, (frame.pts_ms - prev) as f32));
                }
                prev_video_pts = Some(frame.pts_ms);
                model
                    .overlay_series
                    .cts_ms
                    .push((frame.dts_ms, frame.cts_ms as f32));
                let kbps = (byte_len as f32 * 8.0) / (inferred_dur as f32).max(1.0);
                model.overlay_series.bitrate_kbps.push((frame.dts_ms, kbps));

                if frame.is_corrupted || frame.is_error_propagated {
                    if band_start.is_none() {
                        band_start = Some((frame.index, frame.dts_ms));
                    }
                } else if let Some((start_idx, start_dts)) = band_start.take() {
                    let prev_end_dts = session
                        .frames
                        .get(idx.saturating_sub(1))
                        .map(|f| f.dts_ms)
                        .unwrap_or(start_dts);
                    model.error_bands.push(ErrorPropagationBand {
                        start_dts_ms: start_dts,
                        end_dts_ms: prev_end_dts.max(start_dts),
                        start_frame_idx: start_idx,
                        end_frame_idx: idx.saturating_sub(1),
                    });
                }
            }
            FrameKind::Audio => {
                model.max_audio_bytes = model.max_audio_bytes.max(byte_len);
                let is_dtx = byte_len <= 4 || (frame.codec == CodecKind::Opus && byte_len <= 8);
                model.audio_lane.push(AudioPulseItem {
                    frame_id: frame.id,
                    index: frame.index,
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    duration_ms: inferred_dur,
                    byte_len,
                    is_dtx,
                    is_corrupted: frame.is_corrupted,
                });
            }
            FrameKind::Config => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Config,
                });
            }
            FrameKind::Signaling => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Signaling,
                });
            }
            FrameKind::Script => {
                model.event_markers.push(EventPinItem {
                    anchor: EntityAnchor::Frame(frame.id),
                    dts_ms: frame.dts_ms,
                    label: frame.summary.clone(),
                    kind: EventPinKind::Script,
                });
            }
        }

        let category = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => TimelineItemCategory::Video,
            FrameKind::Audio => TimelineItemCategory::Audio,
            FrameKind::Config => TimelineItemCategory::Config,
            FrameKind::Script | FrameKind::Signaling => TimelineItemCategory::Signaling,
        };
        let is_dtx = frame.kind == FrameKind::Audio
            && (byte_len <= 4 || (frame.codec == CodecKind::Opus && byte_len <= 8));
        model.max_frame_bytes = model.max_frame_bytes.max(byte_len);
        model.frame_items.push(TimelineItem {
            anchor: EntityAnchor::Frame(frame.id),
            index: frame.index,
            timestamp_us: frame.dts_ms.saturating_mul(1000),
            duration_us: inferred_dur.saturating_mul(1000),
            byte_len,
            category,
            is_keyframe: frame.kind == FrameKind::VideoKey,
            is_dtx,
            is_corrupted: frame.is_corrupted,
            is_error_propagated: frame.is_error_propagated,
            has_issue,
            label: format!(
                "#{} {} {}",
                frame.index,
                frame.kind.short_badge(),
                frame.codec.short_name()
            ),
            dts_ms: frame.dts_ms,
            pts_ms: frame.pts_ms,
            track_id: Some(frame.track_id),
            frame_id: Some(frame.id),
            packet_id: frame.packet_ids.first().copied(),
        });
    }

    let min_frame_us = model
        .frame_items
        .iter()
        .map(|i| i.timestamp_us)
        .min()
        .unwrap_or(0);
    let max_frame_us = model
        .frame_items
        .iter()
        .map(|i| i.timestamp_us + i.duration_us)
        .max()
        .unwrap_or(min_frame_us);
    model.frame_span_us = min_frame_us..max_frame_us.max(min_frame_us + 1000);

    for (pkt_idx, pkt) in session.packets.iter().enumerate() {
        let next_ts = session
            .packets
            .get(pkt_idx + 1)
            .map(|p| p.arrival_us)
            .unwrap_or(pkt.arrival_us + 10_000);
        let dur_us = (next_ts - pkt.arrival_us).max(1_000);
        let byte_len = pkt.byte_range.len();
        let linked_frame = pkt.frame_id.and_then(|fid| session.frame(fid));
        let pkt_issues = session
            .diagnostics
            .iter()
            .any(|d| d.packet_id == Some(pkt.id));
        let (category, is_keyframe, is_dtx, is_corrupted, is_error_propagated, has_issue) =
            if let Some(frame) = linked_frame {
                let f_issues = !session.issues_for_frame(frame.id).is_empty();
                let cat = match frame.kind {
                    FrameKind::VideoKey | FrameKind::VideoDelta => TimelineItemCategory::Video,
                    FrameKind::Audio => TimelineItemCategory::Audio,
                    FrameKind::Config => TimelineItemCategory::Config,
                    FrameKind::Script | FrameKind::Signaling => TimelineItemCategory::Signaling,
                };
                let dtx = frame.kind == FrameKind::Audio
                    && (frame.byte_range.len() <= 4
                        || (frame.codec == CodecKind::Opus && frame.byte_range.len() <= 8));
                (
                    cat,
                    frame.kind == FrameKind::VideoKey,
                    dtx,
                    frame.is_corrupted,
                    frame.is_error_propagated,
                    pkt_issues || frame.is_corrupted || f_issues,
                )
            } else {
                let cat = match pkt.inspect_target {
                    InspectTarget::FlvHeader
                    | InspectTarget::H264Sps
                    | InspectTarget::H264Pps
                    | InspectTarget::H264AvccConfig
                    | InspectTarget::HevcHvccConfig
                    | InspectTarget::Av1SequenceHeader
                    | InspectTarget::AacAudioSpecificConfig => TimelineItemCategory::Config,
                    InspectTarget::RtspRequest
                    | InspectTarget::RtspResponse
                    | InspectTarget::SdpSession
                    | InspectTarget::StunMessage
                    | InspectTarget::TurnChannelData
                    | InspectTarget::RtcpCompound => TimelineItemCategory::Signaling,
                    InspectTarget::H264Nalu
                    | InspectTarget::HevcNalu
                    | InspectTarget::Av1Obu
                    | InspectTarget::Vp8Frame
                    | InspectTarget::Vp9FrameHeader => TimelineItemCategory::Video,
                    InspectTarget::FlvTag
                    | InspectTarget::RtpPacket
                    | InspectTarget::RtpH264Packet
                    | InspectTarget::RtspInterleaved
                    | InspectTarget::RawBytes => {
                        let p_lc = pkt.protocol.to_ascii_lowercase();
                        if p_lc.contains("audio") {
                            TimelineItemCategory::Audio
                        } else if p_lc.contains("script")
                            || p_lc.contains("rtsp")
                            || p_lc.contains("rtcp")
                            || p_lc.contains("stun")
                            || p_lc.contains("sdp")
                        {
                            TimelineItemCategory::Signaling
                        } else {
                            TimelineItemCategory::Video
                        }
                    }
                };
                (cat, false, false, pkt_issues, false, pkt_issues)
            };

        model.max_packet_bytes = model.max_packet_bytes.max(byte_len);
        model.packet_items.push(TimelineItem {
            anchor: EntityAnchor::Packet(pkt.id),
            index: pkt.index,
            timestamp_us: pkt.arrival_us,
            duration_us: dur_us,
            byte_len,
            category,
            is_keyframe,
            is_dtx,
            is_corrupted,
            is_error_propagated,
            has_issue,
            label: format!("PKT #{} {} ({}B)", pkt.index, pkt.protocol, byte_len),
            dts_ms: linked_frame
                .map(|f| f.dts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            pts_ms: linked_frame
                .map(|f| f.pts_ms)
                .unwrap_or(pkt.arrival_us / 1000),
            track_id: linked_frame.map(|f| f.track_id),
            frame_id: pkt.frame_id,
            packet_id: Some(pkt.id),
        });
    }

    let min_pkt_us = model
        .packet_items
        .iter()
        .map(|i| i.timestamp_us)
        .min()
        .unwrap_or(0);
    let max_pkt_us = model
        .packet_items
        .iter()
        .map(|i| i.timestamp_us + i.duration_us)
        .max()
        .unwrap_or(min_pkt_us);
    model.packet_span_us = min_pkt_us..max_pkt_us.max(min_pkt_us + 1000);

    if let Some((start_idx, start_dts)) = band_start {
        let last_idx = session.frames.len().saturating_sub(1);
        let last_dts = session.frames.last().map(|f| f.dts_ms).unwrap_or(start_dts);
        model.error_bands.push(ErrorPropagationBand {
            start_dts_ms: start_dts,
            end_dts_ms: last_dts.max(start_dts),
            start_frame_idx: start_idx,
            end_frame_idx: last_idx,
        });
    }

    for diag in &session.diagnostics {
        let kind = match diag.severity {
            DiagnosticSeverity::Error => EventPinKind::Error,
            DiagnosticSeverity::Warning => EventPinKind::Warning,
            DiagnosticSeverity::Info => continue,
        };
        if let Some(ts) = diag.timestamp_ms {
            model.event_markers.push(EventPinItem {
                anchor: EntityAnchor::Issue(diag.id),
                dts_ms: ts,
                label: diag.title.clone(),
                kind,
            });
        }
    }

    model
}

/// Project an [`EntityAnchor`] into Zone 3's primary pure-data Stage presentation model.
pub fn project_stage_data(session: &AnalysisSession, anchor: EntityAnchor) -> StageDataKind {
    match anchor {
        EntityAnchor::ContainerHeader => project_container_header_stage(session),
        EntityAnchor::TrackConfig(tid) => project_track_config_stage(session, tid),
        EntityAnchor::Frame(fid) => project_frame_stage(session, fid),
        EntityAnchor::SubUnit(su_id) => project_sub_unit_stage(session, su_id),
        EntityAnchor::Packet(pkt_id) => {
            if let Some(pkt) = session.packet(pkt_id) {
                if let Some(fid) = pkt.frame_id {
                    return project_frame_stage(session, fid);
                }
                return StageDataKind::Signaling {
                    direction: SignalingDirection::NetworkPacket,
                    protocol: pkt.protocol.clone(),
                    headline: format!("Packet #{} · {}", pkt.index, pkt.summary),
                    sections: vec![SummarySection {
                        title: "Packet Metadata".to_owned(),
                        rows: vec![
                            SummaryRow {
                                key: "Arrival".to_owned(),
                                value: format!("{:.2} ms", pkt.arrival_us as f64 / 1000.0),
                            },
                            SummaryRow {
                                key: "Sequence".to_owned(),
                                value: pkt
                                    .seq
                                    .map(|s| s.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            },
                            SummaryRow {
                                key: "Byte Range".to_owned(),
                                value: format!(
                                    "0x{:06x}..0x{:06x} ({} B)",
                                    pkt.byte_range.start,
                                    pkt.byte_range.end,
                                    pkt.byte_range.len()
                                ),
                            },
                        ],
                    }],
                    raw_preview: None,
                };
            }
            StageDataKind::Empty {
                hint: "Packet not found in session",
            }
        }
        EntityAnchor::Signaling(sig_id) => {
            let Some(sig) = session.signaling_event(sig_id) else {
                return StageDataKind::Empty {
                    hint: "Signaling event not found",
                };
            };
            let dir = match sig.direction.as_str() {
                "C->S" | "Outbound" | "Request" => SignalingDirection::ClientToServer,
                "S->C" | "Inbound" | "Response" => SignalingDirection::ServerToClient,
                _ => SignalingDirection::NetworkPacket,
            };
            StageDataKind::Signaling {
                direction: dir,
                protocol: sig.protocol.clone(),
                headline: sig.summary.clone(),
                sections: vec![SummarySection {
                    title: "Signaling Event".to_owned(),
                    rows: vec![
                        SummaryRow {
                            key: "Protocol".to_owned(),
                            value: sig.protocol.clone(),
                        },
                        SummaryRow {
                            key: "Direction".to_owned(),
                            value: sig.direction.clone(),
                        },
                        SummaryRow {
                            key: "Timestamp".to_owned(),
                            value: format!("{:.2} ms", sig.timestamp_us as f64 / 1000.0),
                        },
                        SummaryRow {
                            key: "Size".to_owned(),
                            value: format!("{} B", sig.byte_range.len()),
                        },
                    ],
                }],
                raw_preview: sig.raw_text.clone(),
            }
        }
        EntityAnchor::Issue(diag_id) => {
            let Some(issue) = session.diagnostics.get(diag_id.0 as usize) else {
                return StageDataKind::Empty {
                    hint: "Diagnostic issue not found",
                };
            };
            if let Some(fid) = issue.frame_id {
                project_frame_stage(session, fid)
            } else if let Some(pkt_id) = issue.packet_id {
                project_stage_data(session, EntityAnchor::Packet(pkt_id))
            } else {
                StageDataKind::Empty {
                    hint: "Select a diagnostic bound to a frame or packet",
                }
            }
        }
    }
}

fn project_container_header_stage(session: &AnalysisSession) -> StageDataKind {
    let range_str = session
        .container_header_range
        .as_ref()
        .map(|r| format!("0x{:06x}..0x{:06x} ({} B)", r.start, r.end, r.len()))
        .unwrap_or_else(|| "None".to_owned());

    let track_rows: Vec<SummaryRow> = session
        .tracks
        .iter()
        .map(|t| SummaryRow {
            key: format!("Track #{}", t.id.0),
            value: format!(
                "{} · {}{}",
                t.label,
                t.codec.short_name(),
                match (t.width, t.height, t.sample_rate) {
                    (Some(w), Some(h), _) => format!(" ({w}×{h})"),
                    (_, _, Some(sr)) => format!(" ({sr} Hz)"),
                    _ => String::new(),
                }
            ),
        })
        .collect();

    StageDataKind::Config {
        title: format!("{} Container Header", session.format.short_label()),
        subtitle: format!(
            "{} · {} B · {} frames · {} ms",
            session.name,
            session.summary.total_bytes,
            session.summary.frame_count,
            session.summary.duration_ms
        ),
        sections: vec![
            SummarySection {
                title: "Container & Stream".to_owned(),
                rows: vec![
                    SummaryRow {
                        key: "Format".to_owned(),
                        value: session.format.short_label().to_owned(),
                    },
                    SummaryRow {
                        key: "Header Bytes".to_owned(),
                        value: range_str,
                    },
                    SummaryRow {
                        key: "Packets".to_owned(),
                        value: session.summary.packet_count.to_string(),
                    },
                    SummaryRow {
                        key: "Diagnostics".to_owned(),
                        value: format!(
                            "{} errors, {} warnings",
                            session.summary.error_count, session.summary.warning_count
                        ),
                    },
                ],
            },
            SummarySection {
                title: "Media Tracks".to_owned(),
                rows: track_rows,
            },
        ],
        sub_units: Vec::new(),
    }
}

fn project_track_config_stage(session: &AnalysisSession, track_id: TrackId) -> StageDataKind {
    if let Some(cfg) = session
        .frames
        .iter()
        .find(|f| f.track_id == track_id && f.kind == FrameKind::Config)
    {
        return project_frame_stage(session, cfg.id);
    }
    let Some(track) = session.track(track_id) else {
        return StageDataKind::Empty {
            hint: "Track not found",
        };
    };
    let mut rows = vec![
        SummaryRow {
            key: "Track".to_owned(),
            value: track.label.clone(),
        },
        SummaryRow {
            key: "Codec".to_owned(),
            value: track.codec.short_name().to_owned(),
        },
        SummaryRow {
            key: "Timescale".to_owned(),
            value: format!("{} Hz", track.timescale),
        },
    ];
    if let (Some(w), Some(h)) = (track.width, track.height) {
        rows.push(SummaryRow {
            key: "Dimensions".to_owned(),
            value: format!("{w} × {h}"),
        });
    }
    if let Some(sr) = track.sample_rate {
        rows.push(SummaryRow {
            key: "Audio Params".to_owned(),
            value: format!("{sr} Hz · {} ch", track.channels.unwrap_or(0)),
        });
    }
    StageDataKind::Config {
        title: format!("Track Config · {}", track.label),
        subtitle: track.codec.short_name().to_owned(),
        sections: vec![SummarySection {
            title: "Track Parameters".to_owned(),
            rows,
        }],
        sub_units: Vec::new(),
    }
}

fn project_frame_stage(session: &AnalysisSession, frame_id: FrameId) -> StageDataKind {
    let Some(frame) = session.frame(frame_id) else {
        return StageDataKind::Empty {
            hint: "Select a frame from Timeline or List",
        };
    };
    let track = session.track(frame.track_id);

    match frame.kind {
        FrameKind::VideoKey | FrameKind::VideoDelta => StageDataKind::Video {
            frame_id,
            meta: VideoMetaSummary {
                codec: frame.codec.short_name().to_owned(),
                kind_badge: frame.kind.short_badge(),
                dimensions: track.and_then(|t| t.width.zip(t.height)),
                dts_ms: frame.dts_ms,
                pts_ms: frame.pts_ms,
                cts_ms: frame.cts_ms,
                byte_len: frame.byte_range.len(),
                gop_index: frame.gop_index,
            },
        },
        FrameKind::Audio => {
            let is_dtx = frame.byte_range.len() <= 4
                || (frame.codec == CodecKind::Opus && frame.byte_range.len() <= 8);
            let approx_kbps = frame
                .duration_ms
                .filter(|&d| d > 0)
                .map(|d| ((frame.byte_range.len() as u64 * 8) / d as u64) as u32);
            let av_offset_ms = nearest_video_pts(session, frame_id, frame.pts_ms)
                .map(|v_pts| frame.pts_ms - v_pts);
            let envelope_window = build_audio_envelope_window(session, frame_id, 18);

            StageDataKind::Audio {
                frame_id,
                params: AudioMetaSummary {
                    codec: frame.codec.short_name().to_owned(),
                    sample_rate: track.and_then(|t| t.sample_rate),
                    channels: track.and_then(|t| t.channels),
                    dts_ms: frame.dts_ms,
                    pts_ms: frame.pts_ms,
                    duration_ms: frame.duration_ms,
                    byte_len: frame.byte_range.len(),
                    approx_kbps,
                    is_dtx,
                },
                av_offset_ms,
                envelope_window,
            }
        }
        FrameKind::Config => {
            let mut rows = vec![
                SummaryRow {
                    key: "Codec".to_owned(),
                    value: frame.codec.short_name().to_owned(),
                },
                SummaryRow {
                    key: "Track".to_owned(),
                    value: track
                        .map(|t| t.label.clone())
                        .unwrap_or_else(|| format!("#{}", frame.track_id.0)),
                },
                SummaryRow {
                    key: "DTS / PTS".to_owned(),
                    value: format!("{} ms / {} ms", frame.dts_ms, frame.pts_ms),
                },
                SummaryRow {
                    key: "Size".to_owned(),
                    value: format!(
                        "{} B (payload {} B)",
                        frame.byte_range.len(),
                        frame.payload_range.len()
                    ),
                },
            ];
            if let Some(t) = track {
                if let (Some(w), Some(h)) = (t.width, t.height) {
                    rows.push(SummaryRow {
                        key: "Picture".to_owned(),
                        value: format!("{w} × {h}"),
                    });
                }
                if let Some(sr) = t.sample_rate {
                    rows.push(SummaryRow {
                        key: "Audio Format".to_owned(),
                        value: format!("{sr} Hz · {} ch", t.channels.unwrap_or(0)),
                    });
                }
            }
            let sub_units = session
                .sub_units_of(frame_id)
                .into_iter()
                .filter(|s| s.inspect_target != InspectTarget::FlvTag)
                .map(|s| (s.id, s.label.clone()))
                .collect();

            StageDataKind::Config {
                title: format!(
                    "Decoder Config #{} · {}",
                    frame.index,
                    frame.codec.short_name()
                ),
                subtitle: frame.summary.clone(),
                sections: vec![SummarySection {
                    title: "Configuration Record".to_owned(),
                    rows,
                }],
                sub_units,
            }
        }
        FrameKind::Script | FrameKind::Signaling => {
            let direction = if frame.kind == FrameKind::Script {
                SignalingDirection::LocalMeta
            } else {
                SignalingDirection::NetworkPacket
            };
            StageDataKind::Signaling {
                direction,
                protocol: frame.codec.short_name().to_owned(),
                headline: frame.summary.clone(),
                sections: vec![SummarySection {
                    title: "Metadata / Control Frame".to_owned(),
                    rows: vec![
                        SummaryRow {
                            key: "Frame Index".to_owned(),
                            value: format!("#{}", frame.index),
                        },
                        SummaryRow {
                            key: "Timestamp".to_owned(),
                            value: format!("DTS {} ms · PTS {} ms", frame.dts_ms, frame.pts_ms),
                        },
                        SummaryRow {
                            key: "Byte Range".to_owned(),
                            value: format!(
                                "0x{:06x}..0x{:06x} ({} B)",
                                frame.byte_range.start,
                                frame.byte_range.end,
                                frame.byte_range.len()
                            ),
                        },
                    ],
                }],
                raw_preview: None,
            }
        }
    }
}

fn project_sub_unit_stage(session: &AnalysisSession, su_id: SubUnitId) -> StageDataKind {
    let Some(sub) = session.sub_unit(su_id) else {
        return StageDataKind::Empty {
            hint: "Sub-unit not found",
        };
    };
    match sub.inspect_target {
        InspectTarget::H264Sps
        | InspectTarget::H264Pps
        | InspectTarget::H264AvccConfig
        | InspectTarget::HevcHvccConfig
        | InspectTarget::Av1SequenceHeader
        | InspectTarget::AacAudioSpecificConfig => StageDataKind::Config {
            title: sub.label.clone(),
            subtitle: format!(
                "Codec Config Sub-Unit · {} B (0x{:06x}..0x{:06x})",
                sub.byte_range.len(),
                sub.byte_range.start,
                sub.byte_range.end
            ),
            sections: vec![SummarySection {
                title: "Unit Location".to_owned(),
                rows: vec![
                    SummaryRow {
                        key: "Parent Frame".to_owned(),
                        value: format!("#{}", sub.frame_id.0),
                    },
                    SummaryRow {
                        key: "Size".to_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    },
                ],
            }],
            sub_units: vec![(sub.id, sub.label.clone())],
        },
        InspectTarget::SdpSession | InspectTarget::RtspRequest | InspectTarget::RtspResponse => {
            let preview = session
                .source
                .slice_bytes(sub.byte_range.clone())
                .ok()
                .and_then(|b| std::str::from_utf8(&b).ok().map(|s| s.to_owned()));
            StageDataKind::Signaling {
                direction: SignalingDirection::ServerToClient,
                protocol: super_sub_badge(&sub.kind).to_owned(),
                headline: sub.label.clone(),
                sections: vec![SummarySection {
                    title: "Signaling Payload".to_owned(),
                    rows: vec![SummaryRow {
                        key: "Size".to_owned(),
                        value: format!("{} B", sub.byte_range.len()),
                    }],
                }],
                raw_preview: preview,
            }
        }
        _ => project_frame_stage(session, sub.frame_id),
    }
}

fn nearest_video_pts(
    session: &AnalysisSession,
    audio_frame_id: FrameId,
    audio_pts: i64,
) -> Option<i64> {
    let idx = (audio_frame_id.0 as usize).min(session.frames.len());
    let before = session.frames[..idx]
        .iter()
        .rev()
        .find(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
    let after = session.frames[idx..]
        .iter()
        .find(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
    match (before, after) {
        (Some(b), Some(a)) => {
            if (audio_pts - b.pts_ms).abs() <= (a.pts_ms - audio_pts).abs() {
                Some(b.pts_ms)
            } else {
                Some(a.pts_ms)
            }
        }
        (Some(b), None) => Some(b.pts_ms),
        (None, Some(a)) => Some(a.pts_ms),
        (None, None) => None,
    }
}

fn build_audio_envelope_window(
    session: &AnalysisSession,
    current_id: FrameId,
    half_span: usize,
) -> AudioEnvelopeWindow {
    let audio_frames: Vec<_> = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .collect();
    if audio_frames.is_empty() {
        return AudioEnvelopeWindow {
            bars: Vec::new(),
            current_pos: 0,
        };
    }
    let pos = audio_frames
        .iter()
        .position(|f| f.id == current_id)
        .unwrap_or(0);
    let start = pos.saturating_sub(half_span);
    let end = (pos + half_span + 1).min(audio_frames.len());
    let slice = &audio_frames[start..end];
    let max_bytes = slice
        .iter()
        .map(|f| f.byte_range.len())
        .max()
        .unwrap_or(1)
        .max(1);

    let bars = slice
        .iter()
        .map(|f| {
            let len = f.byte_range.len();
            let is_dtx = len <= 4 || (f.codec == CodecKind::Opus && len <= 8);
            AudioEnvelopeBar {
                frame_id: f.id,
                dts_ms: f.dts_ms,
                energy: (len as f32 / max_bytes as f32).clamp(0.08, 1.0),
                is_dtx,
            }
        })
        .collect();

    AudioEnvelopeWindow {
        bars,
        current_pos: pos - start,
    }
}

const fn super_sub_badge(kind: &SubUnitKind) -> &'static str {
    match kind {
        SubUnitKind::FlvHeader => "HDR",
        SubUnitKind::FlvTag => "FLV",
        SubUnitKind::H264Nalu { .. } => "AVC",
        SubUnitKind::HevcNalu { .. } => "HEVC",
        SubUnitKind::Av1Obu { .. } => "AV1",
        SubUnitKind::Av1SequenceHeader => "SEQ",
        SubUnitKind::Vp8Frame => "VP8",
        SubUnitKind::Vp9Frame => "VP9",
        SubUnitKind::AacAdtsFrame => "ADTS",
        SubUnitKind::AvcDecoderConfig => "avcC",
        SubUnitKind::HevcDecoderConfig => "hvcC",
        SubUnitKind::AudioSpecificConfig => "ASC",
        SubUnitKind::RtpPacket { .. } => "RTP",
        SubUnitKind::RtcpCompound => "RTCP",
        SubUnitKind::StunMessage => "STUN",
        SubUnitKind::TurnChannelData => "TURN",
        SubUnitKind::RtspMessage => "RTSP",
        SubUnitKind::SdpSession => "SDP",
        SubUnitKind::RawPayload => "RAW",
    }
}

/// Logical navigation target emitted by contextual semantic actions on syntax or metadata nodes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ViewTarget {
    SelectAnchor(EntityAnchor),
    SelectLayer(LayerRole),
    ApplyFilter(String),
    InspectByteRange(Range<usize>),
}

/// Actionable affordance derived from inspecting a [`wire_codec::SyntaxNode`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticAction {
    pub label: String,
    pub target: ViewTarget,
}

/// Derive contextual cross-view navigation actions for an inspected [`wire_codec::SyntaxNode`].
pub fn actions_for_syntax_node(node: &wire_codec::SyntaxNode) -> Vec<SemanticAction> {
    let mut actions = Vec::new();
    let name_lc = node.name().to_ascii_lowercase();

    match &node.value {
        wire_codec::SyntaxValue::UInt(v) => {
            if name_lc.contains("sps") && name_lc.contains("id") {
                actions.push(SemanticAction {
                    label: format!("Filter SPS id {v}"),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            } else if name_lc.contains("pps") && name_lc.contains("id") {
                actions.push(SemanticAction {
                    label: format!("Filter PPS id {v}"),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            } else {
                actions.push(SemanticAction {
                    label: format!("Filter {} == {v}", node.name()),
                    target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
                });
            }
        }
        wire_codec::SyntaxValue::Bool(v) => {
            actions.push(SemanticAction {
                label: format!("Filter {} == {v}", node.name()),
                target: ViewTarget::ApplyFilter(format!("syntax.{} == {v}", node.name())),
            });
        }
        wire_codec::SyntaxValue::BytesRange { start, len } if *len > 0 => {
            let s = *start as usize;
            let e = s + *len as usize;
            actions.push(SemanticAction {
                label: format!("Highlight bytes {s}..{e}"),
                target: ViewTarget::InspectByteRange(s..e),
            });
        }
        _ => {}
    }

    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo;

    #[test]
    fn test_lineage_role_memory_and_siblings() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();

        let avcc = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == CodecKind::H264)
            .unwrap();
        let mut stack = session.resolve_lineage(EntityAnchor::Frame(avcc.id));
        assert_eq!(stack.slots.len(), 2);
        assert_eq!(stack.slots[0].role, LayerRole::Frame);
        assert_eq!(stack.slots[1].role, LayerRole::CodecConfig);

        // Selecting preferred role remembers user depth choice
        stack.select_preferred_role(LayerRole::Frame);
        assert_eq!(stack.active_slot, 0);
        assert_eq!(stack.active_node().unwrap().role, LayerRole::Frame);

        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut key_stack = session.resolve_lineage(EntityAnchor::Frame(key.id));
        key_stack.select_preferred_role(LayerRole::CodecUnit);
        assert_eq!(key_stack.active_node().unwrap().role, LayerRole::CodecUnit);
    }

    #[test]
    fn test_timeline_model_and_stage_projection() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();

        let tl = build_timeline_model(&session);
        assert!(!tl.video_lane.is_empty());
        assert!(!tl.audio_lane.is_empty());
        assert!(!tl.event_markers.is_empty());
        assert!(!tl.error_bands.is_empty());
        assert_eq!(tl.frame_items.len(), session.frames.len());
        assert_eq!(tl.packet_items.len(), session.packets.len());
        assert!(
            tl.frame_items
                .iter()
                .any(|i| i.category == TimelineItemCategory::Config)
        );
        assert!(
            tl.frame_items
                .iter()
                .any(|i| i.category == TimelineItemCategory::Audio)
        );
        assert!(tl.frame_span_us.end > tl.frame_span_us.start);
        assert!(tl.packet_span_us.end > tl.packet_span_us.start);

        // Container Header -> Config card
        let hdr_stage = project_stage_data(&session, EntityAnchor::ContainerHeader);
        assert!(matches!(hdr_stage, StageDataKind::Config { .. }));

        // Video Keyframe -> Video stage
        let vkey = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        assert!(matches!(
            project_stage_data(&session, EntityAnchor::Frame(vkey.id)),
            StageDataKind::Video { .. }
        ));

        // Audio Frame -> Audio stage with envelope window
        let aud = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        match project_stage_data(&session, EntityAnchor::Frame(aud.id)) {
            StageDataKind::Audio {
                envelope_window, ..
            } => {
                assert!(!envelope_window.bars.is_empty());
            }
            other => panic!("expected Audio stage, got {other:?}"),
        }

        // Script / Metadata -> Signaling stage
        let script = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Script)
            .unwrap();
        assert!(matches!(
            project_stage_data(&session, EntityAnchor::Frame(script.id)),
            StageDataKind::Signaling {
                direction: SignalingDirection::LocalMeta,
                ..
            }
        ));
    }

    #[test]
    fn test_actions_for_syntax_node() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let avcc = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == CodecKind::H264)
            .unwrap();
        let stack = session.resolve_lineage(EntityAnchor::Frame(avcc.id));
        let codec_node = stack.active_node().expect("active node");
        let view = crate::inspect::inspect_lineage_node(&session, codec_node).expect("inspect");
        let prof_node = view
            .tree
            .find_by_path("AVCProfileIndication")
            .expect("avcC profile syntax node");
        let actions = actions_for_syntax_node(prof_node);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a.target, ViewTarget::ApplyFilter(ref q) if q.contains("syntax.AVCProfileIndication")))
        );
    }
}
