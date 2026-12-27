use std::borrow::Cow;
use std::collections::VecDeque;

use crate::{ReferenceSlot, TimelineItemCategory};
use analyzer_core::{
    EntityAnchor, FrameId, InspectTarget, LayerRole, PacketId, SubUnitId, TrackId, TrackKind,
};
use rust_i18n::t;
use serde::{Deserialize, Serialize};
use wire_codec::NodeId;

/// Monotonically assigned identifier for an open [`crate::SessionState`] tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionId(pub u64);

/// Monotonically assigned identifier tracking asynchronous adapter work (`OpenFiles`, `LiveCapture`, `Export`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(pub u64);

/// Per-session decode request generation used to drop stale audio and video results.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct DecodeGen(pub u64);

impl DecodeGen {
    #[inline]
    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AnalysisView {
    #[default]
    Overview,
    Timing,
    Bitstream,
    Video,
    Audio,
}

impl AnalysisView {
    pub const ALL: [Self; 5] = [
        Self::Overview,
        Self::Timing,
        Self::Bitstream,
        Self::Video,
        Self::Audio,
    ];

    pub fn label(self) -> Cow<'static, str> {
        self.label_in(&rust_i18n::locale())
    }

    pub fn label_in(self, language: &str) -> Cow<'static, str> {
        match self {
            Self::Overview => t!("action_overview", locale = language),
            Self::Timing => t!("action_timing", locale = language),
            Self::Bitstream => t!("workspace_bitstream", locale = language),
            Self::Video => t!("action_video", locale = language),
            Self::Audio => t!("action_audio", locale = language),
        }
    }

    pub const fn track_kind(self) -> Option<TrackKind> {
        match self {
            Self::Video => Some(TrackKind::Video),
            Self::Audio => Some(TrackKind::Audio),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ListViewTab {
    #[default]
    MediaFrames,
    Packets,
    Transport,
    Signaling,
}

/// Capturing media alone is irreversible. Hiding retained HTTP records is a
/// per-tab display preference and never mutates an immutable capture snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TransportView {
    #[default]
    Full,
    MediaOnly,
    NotCaptured,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum InspectorTab {
    #[default]
    SyntaxHex,
    Problems,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimelineAxisMode {
    Source,
    #[default]
    Decode,
    Presentation,
    Arrival,
    PictureOrder,
}

/// Shared timeline granularity. Only media with a presentation clock can use Time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimelineDimension {
    #[default]
    Time,
    Frames,
    Packets,
}

/// Category visibility filter for the record strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TimelineTypeFilter {
    pub video: bool,
    pub audio: bool,
    pub config: bool,
    pub signaling: bool,
}

impl Default for TimelineTypeFilter {
    fn default() -> Self {
        Self {
            video: true,
            audio: true,
            config: true,
            signaling: true,
        }
    }
}

impl TimelineTypeFilter {
    #[inline]
    pub const fn matches(self, cat: TimelineItemCategory) -> bool {
        match cat {
            TimelineItemCategory::Video => self.video,
            TimelineItemCategory::Audio => self.audio,
            TimelineItemCategory::Config => self.config,
            TimelineItemCategory::Signaling => self.signaling,
        }
    }

    pub fn toggle(&mut self, cat: TimelineItemCategory) {
        match cat {
            TimelineItemCategory::Video => self.video = !self.video,
            TimelineItemCategory::Audio => self.audio = !self.audio,
            TimelineItemCategory::Config => self.config = !self.config,
            TimelineItemCategory::Signaling => self.signaling = !self.signaling,
        }
    }
}

/// Optional numeric polyline overlaid on top of the record strip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimelineCurveOverlay {
    #[default]
    None,
    BitrateKbps,
    DeltaPtsMs,
    CtsMs,
}

impl TimelineCurveOverlay {
    pub fn label(self) -> Cow<'static, str> {
        match self {
            Self::None => t!("curve_off"),
            Self::BitrateKbps => t!("curve_rate"),
            Self::DeltaPtsMs => t!("curve_pts"),
            Self::CtsMs => t!("curve_cts"),
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::None => Self::BitrateKbps,
            Self::BitrateKbps => Self::DeltaPtsMs,
            Self::DeltaPtsMs => Self::CtsMs,
            Self::CtsMs => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum InspectorDataMode {
    #[default]
    Auto,
    ForceHex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FilterPreset {
    #[default]
    None,
    Keyframes,
    Errors,
    VideoOnly,
    NonZeroCts,
}

impl FilterPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Keyframes => "frame.type == \"key\"",
            Self::Errors => "frame.has_issue == true",
            Self::VideoOnly => "track.kind == \"video\"",
            Self::NonZeroCts => "frame.cts != 0",
        }
    }
}

/// Slot role for single-stream vs side-by-side A/B comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SessionSlot {
    Primary,
    Secondary,
}

/// Axis along which Primary and Secondary sessions lockstep when [`SyncLink::locked`] is true.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum SyncMode {
    #[default]
    Off,
    Pts,
    Dts,
    FrameIndex,
    ArrivalUs,
}

/// A/B comparison synchronization configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncLink {
    pub mode: SyncMode,
    pub locked: bool,
}

/// Target element for frontends that support programmatic scroll-into-view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrollTarget {
    TimelineFrame(FrameId),
    TimelinePacket(PacketId),
    ListRow(usize),
    SyntaxNode(NodeId),
    HexByte(usize),
}

/// Sequenced scroll request emitted by the headless engine for frontend viewports to consume once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScrollRequest {
    pub session_id: SessionId,
    pub seq: u64,
    pub target: ScrollTarget,
}

/// Modal / command overlay state coordinated through the engine.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum OverlayState {
    #[default]
    None,
    CommandPalette {
        query: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReferenceScope {
    Block,
    Picture,
    Gop,
}

/// A record-only pin from existing settings selects that record's default output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct VideoPin {
    pub frame: FrameId,
    pub selection: analyzer_playback::VideoSelection,
}

fn read_pin<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<VideoPin, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Saved {
        Record(FrameId),
        Selected(VideoPin),
    }
    Ok(match Saved::deserialize(deserializer)? {
        Saved::Record(frame) => VideoPin {
            frame,
            selection: Default::default(),
        },
        Saved::Selected(pin) => pin,
    })
}

/// A pin is relative to a session and survives stepping through pictures.
/// A prediction slot only has meaning in its owning picture and slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoComparison {
    Pinned(#[serde(deserialize_with = "read_pin")] VideoPin),
    Reference(ReferenceSlot),
}

impl VideoComparison {
    pub fn reference(self) -> Option<ReferenceSlot> {
        match self {
            Self::Reference(slot) => Some(slot),
            Self::Pinned(_) => None,
        }
    }
}

/// Hover, drag, pan and decoded surfaces are owned by the presentation layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoFocus {
    pub graph: Option<ReferenceScope>,
    pub probe: Option<(u32, u32)>,
    #[serde(default)]
    pub component: analyzer_playback::reconstruction::Component,
    pub comparison: Option<VideoComparison>,
}

impl Default for VideoFocus {
    fn default() -> Self {
        Self {
            graph: Some(ReferenceScope::Picture),
            probe: None,
            component: Default::default(),
            comparison: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioScope {
    Context,
    Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioPlot {
    Waveform,
    Spectrum,
}

/// Navigation stores the sample index, FFT bin and presentation choices. PCM,
/// scrolling, output devices and playback are owned by the active window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFocus {
    pub scope: AudioScope,
    pub plot: AudioPlot,
    #[serde(default)]
    pub channel: usize,
    pub bin: Option<usize>,
    pub sample: Option<usize>,
    pub seconds: u32,
}

impl AudioFocus {
    /// A selection can outlive its frame. Keep it in navigation history,
    /// but leave a shorter frame unpinned if it has no corresponding sample.
    pub fn frame_sample(self, samples_per_channel: usize) -> Option<usize> {
        self.sample.filter(|&i| i < samples_per_channel)
    }
}

impl Default for AudioFocus {
    fn default() -> Self {
        Self {
            scope: AudioScope::Context,
            plot: AudioPlot::Waveform,
            channel: 0,
            bin: None,
            sample: None,
            seconds: 5,
        }
    }
}

/// Stable identity for a manually selected layer, including packet siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectLayer {
    pub role: LayerRole,
    pub target: InspectTarget,
    pub packet: Option<PacketId>,
    pub unit: Option<SubUnitId>,
}

impl From<&analyzer_core::LineageNode> for InspectLayer {
    fn from(node: &analyzer_core::LineageNode) -> Self {
        Self {
            role: node.role,
            target: node.target,
            packet: node.packet_id,
            unit: node.sub_unit_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldPosition {
    pub target: InspectTarget,
    pub path: String,
    pub byte: Option<usize>,
    /// Explicit bit within `byte`. A field or byte selection has no bit cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit: Option<u8>,
    /// Local byte used to reveal a folded field, independent of a hex cursor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_byte: Option<usize>,
    /// Position used to resolve a pending page, including byte-only requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_bit: Option<u8>,
    pub embedded_packet: Option<PacketId>,
}

/// Preserve the original anchor even after stepping between slices of a picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavEntry {
    /// Snapshot-local analytical identities cannot be restored in a different input.
    #[serde(skip)]
    pub analysis: Option<analyzer_core::AnalysisKey>,
    #[serde(default)]
    pub audio_track: Option<TrackId>,
    #[serde(default)]
    pub video_track: Option<TrackId>,
    pub anchor: EntityAnchor,
    pub role: LayerRole,
    /// Stable across late packet links, unlike a slot or sibling index.
    #[serde(default)]
    pub codec_unit: Option<SubUnitId>,
    #[serde(default)]
    pub view: AnalysisView,
    /// Diagnostics and syntax can share an anchor. Keep the evidence the
    /// user chose, including a byte inspection of an otherwise textual record.
    #[serde(default)]
    pub inspector_tab: InspectorTab,
    #[serde(default)]
    pub data_mode: InspectorDataMode,
    pub byte_domain: Option<crate::ByteDomain>,
    pub syntax_scope: crate::SyntaxScope,
    pub clock: TimelineAxisMode,
    pub timing_mode: crate::TimingMode,
    #[serde(default)]
    pub video: VideoFocus,
    pub audio: AudioFocus,
    #[serde(default)]
    pub field: Option<FieldPosition>,
    #[serde(default)]
    pub layer: Option<InspectLayer>,
    /// The presentation instant before a cross-track view switch.
    #[serde(default)]
    pub aligned_from: Option<FrameId>,
    /// A packet, issue or codec unit may represent the same picture.
    #[serde(default)]
    pub frame: Option<FrameId>,
}

/// Bounded browser-style Back/Forward anchor history stack per session.
#[derive(Debug, Clone, Default)]
pub struct NavHistory {
    back: VecDeque<NavEntry>,
    forward: Vec<NavEntry>,
    max_entries: usize,
    pub(crate) hide_transport: bool,
}

impl NavHistory {
    pub fn new(max_entries: usize) -> Self {
        Self {
            back: VecDeque::with_capacity(max_entries.min(64)),
            forward: Vec::new(),
            max_entries: max_entries.max(1),
            hide_transport: false,
        }
    }

    pub(crate) fn visible(&self, entry: &NavEntry) -> bool {
        !self.hide_transport || !matches!(entry.anchor, EntityAnchor::Transport(_))
    }

    pub(crate) fn previous_frame(&self, id: FrameId) -> Option<&NavEntry> {
        self.back
            .iter()
            .rev()
            .find(|entry| self.visible(entry) && entry.frame == Some(id))
    }

    pub fn can_back(&self) -> bool {
        self.back.iter().rev().any(|entry| self.visible(entry))
    }

    pub fn can_forward(&self) -> bool {
        self.forward.iter().rev().any(|entry| self.visible(entry))
    }

    pub fn push(&mut self, current: NavEntry) {
        self.forward.clear();
        if self.back.back() == Some(&current) {
            return;
        }
        if self.back.len() >= self.max_entries {
            self.back.pop_front();
        }
        self.back.push_back(current);
    }

    pub fn step_back(&mut self, current: NavEntry) -> Option<NavEntry> {
        let index = self.back.iter().rposition(|entry| self.visible(entry))?;
        self.forward.push(current);
        self.forward.extend(self.back.drain(index + 1..).rev());
        self.back.pop_back()
    }

    pub fn step_forward(&mut self, current: NavEntry) -> Option<NavEntry> {
        let index = self.forward.iter().rposition(|entry| self.visible(entry))?;
        self.back.push_back(current);
        self.back.extend(self.forward.drain(index + 1..).rev());
        self.back
            .drain(..self.back.len().saturating_sub(self.max_entries));
        self.forward.pop()
    }
}

/// Summary reported back from the decode adapter after decoding a video frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodeSummary {
    pub session_id: SessionId,
    pub frame_id: FrameId,
    pub decode_gen: DecodeGen,
    pub width: u32,
    pub height: u32,
    pub corrupted: bool,
    pub error: Option<String>,
}
