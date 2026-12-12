use std::collections::VecDeque;

use crate::TimelineItemCategory;
use analyzer_core::{EntityAnchor, FrameId, LayerRole, PacketId, SubUnitId};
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
pub enum WorkspaceMode {
    #[default]
    Workbench,
    Review,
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
    TimeProportional,
    #[default]
    IndexUniform,
}

/// Primary unit dimension displayed on Zone 1 Timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimelineDimension {
    #[default]
    Frames,
    Packets,
}

/// Category visibility filter for the unified single-row Zone 1 Timeline.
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

/// Optional numeric polyline overlaid on top of Zone 1 Timeline Canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TimelineCurveOverlay {
    #[default]
    None,
    BitrateKbps,
    DeltaPtsMs,
    CtsMs,
}

impl TimelineCurveOverlay {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "Curve: Off",
            Self::BitrateKbps => "Curve: Bitrate",
            Self::DeltaPtsMs => "Curve: ΔPTS",
            Self::CtsMs => "Curve: CTS",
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

/// Declared frontend capabilities so the engine/presenters can degrade gracefully (e.g. TUI vs GPUI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendCapabilities {
    pub supports_pixel_stage: bool,
    pub supports_mouse_probe: bool,
    pub supports_docking: bool,
    pub supports_file_dialogs: bool,
}

impl FrontendCapabilities {
    pub const fn gpui() -> Self {
        Self {
            supports_pixel_stage: true,
            supports_mouse_probe: true,
            supports_docking: true,
            supports_file_dialogs: true,
        }
    }

    pub const fn tui() -> Self {
        Self {
            supports_pixel_stage: false,
            supports_mouse_probe: false,
            supports_docking: false,
            supports_file_dialogs: false,
        }
    }
}

impl Default for FrontendCapabilities {
    fn default() -> Self {
        Self::gpui()
    }
}

/// Preserve the original anchor even after stepping between slices of a picture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavEntry {
    pub anchor: EntityAnchor,
    pub role: LayerRole,
    /// Stable across late packet links, unlike a slot or sibling index.
    #[serde(default)]
    pub codec_unit: Option<SubUnitId>,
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

    fn visible(&self, entry: &NavEntry) -> bool {
        !self.hide_transport || !matches!(entry.anchor, EntityAnchor::Transport(_))
    }

    pub fn can_back(&self) -> bool {
        self.back.iter().rev().any(|entry| self.visible(entry))
    }

    pub fn can_forward(&self) -> bool {
        self.forward.iter().rev().any(|entry| self.visible(entry))
    }

    pub fn push(&mut self, current: NavEntry) {
        if self.back.back() == Some(&current) {
            return;
        }
        if self.back.len() >= self.max_entries {
            self.back.pop_front();
        }
        self.back.push_back(current);
        self.forward.clear();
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
