use std::path::PathBuf;

use crate::{TimelineItemCategory, ViewTarget};
use analyzer_core::{
    EntityAnchor, FrameId, InspectTarget, PacketId, SignalingId, TrackId, TransportId,
};
use wire_codec::{BitPos, NodeId};

use crate::session_state::PreparedSession;
use crate::types::{
    DecodeGen, DecodeSummary, FilterPreset, InspectorDataMode, InspectorTab, ListViewTab,
    OverlayState, ScrollRequest, SessionId, SyncLink, TaskId, TimelineAxisMode,
    TimelineCurveOverlay, TimelineDimension,
};

/// Intent dispatched from any frontend (GPUI panel, keybinding, TUI input, CLI) into [`crate::WorkspaceEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    // Session & File / Live I/O
    SwitchTab(SessionId),
    CloseTab(SessionId),
    OpenPaths(Vec<PathBuf>),
    RequestOpenFileDialog,
    ToggleLiveBar,
    StartLiveCapture {
        url: String,
        strip_transport: bool,
    },
    SetStripTransport(bool),
    ToggleLivePause,
    SetLiveFollow(bool),
    StopLiveCapture,

    // Workspace Layout & Mode
    ToggleReviewMode,
    SetEditingInput(bool),
    SetListTab(ListViewTab),
    SetInspectorTab(InspectorTab),
    SetTimelineAxis(TimelineAxisMode),
    SetTimelineDimension(TimelineDimension),
    ToggleTimelineCategory(TimelineItemCategory),
    SetTimelineCurve(TimelineCurveOverlay),
    SetInspectorDataMode(InspectorDataMode),
    SetSyncLink(SyncLink),
    SetSecondaryTab(Option<SessionId>),
    SetOverlay(OverlayState),
    ClearStatus,

    // Cross-Layer Selection & Stepping
    SelectAnchor(EntityAnchor),
    StepFrame(isize),
    StepKeyframe {
        forward: bool,
    },
    StepProblem {
        forward: bool,
    },
    StepFilterMatch {
        forward: bool,
    },
    NavigateBack,
    NavigateForward,
    ClearSelection,

    // Lineage & Syntax Inspector
    SelectLineageSlot(usize),
    StepLineageSibling {
        slot_idx: usize,
        delta: isize,
    },
    SelectSyntaxNode(NodeId),
    /// Inspect an entire, locally contiguous FLV packet on first expansion.
    ExpandTransportPacket(NodeId),
    StepSyntaxNode {
        forward: bool,
    },
    SelectBit(BitPos),
    SelectByteOffset(usize),
    SelectStreamByteOffset(usize),
    TogglePathCollapsed {
        target: InspectTarget,
        path: String,
    },
    ToggleWatchPath(String),
    ToggleExpandedFrame(FrameId),
    ToggleExpandedPacket(PacketId),
    ToggleExpandedSignaling(SignalingId),
    ToggleExpandedTransport(TransportId),
    /// Show all FLV packets overlapping this record without changing the selected buffer.
    RevealTransportPackets(TransportId),
    ExecuteSemanticAction(ViewTarget),

    // Filtering
    SetFilterInput(String),
    ApplyFilterPreset(FilterPreset),
    ToggleFilterMode,
    ToggleTrackFilter(TrackId),
    ToggleQuickKeyframes,
    ToggleQuickErrors,
    ToggleQuickVideo,
    ToggleQuickAudio,
    ClearFilter,

    // Marks & Export
    MarkIn,
    MarkOut,
    SetMarkIn(usize),
    SetMarkOut(usize),
    SetMarkRange(Option<(usize, usize)>),
    ClearMarks,
    RequestExportSlice,
    RequestExportReport,
}

/// Side effect emitted by [`crate::WorkspaceEngine`] for the platform adapter (`EngineStore` / TUI runner) to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEffect {
    DecodeFrame {
        session_id: SessionId,
        frame_id: FrameId,
        decode_gen: DecodeGen,
    },
    OpenFileDialog,
    OpenFiles {
        task_id: TaskId,
        paths: Vec<PathBuf>,
    },
    StartLiveCapture {
        task_id: TaskId,
        url: String,
        strip_transport: bool,
    },
    StopLiveCapture {
        session_id: SessionId,
    },
    ExportSlice {
        task_id: TaskId,
        session_id: SessionId,
    },
    ExportReport {
        task_id: TaskId,
        session_id: SessionId,
    },
    Scroll(ScrollRequest),
}

/// Asynchronous completion event fed back from adapters into [`crate::WorkspaceEngine::apply_event`].
#[derive(Debug, Clone)]
pub enum AppEvent {
    FrameDecoded(DecodeSummary),
    /// The adapter caches the PCM analysis or its error for this generation.
    AudioDecoded {
        session_id: SessionId,
        frame_id: FrameId,
        decode_gen: DecodeGen,
    },
    FilesOpened {
        task_id: TaskId,
        sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
        errors: Vec<String>,
    },
    LiveSessionStarted {
        task_id: TaskId,
        title: String,
        session: PreparedSession,
    },
    LiveSnapshot {
        session_id: SessionId,
        session: PreparedSession,
    },
    /// Last immutable snapshot after a natural end or explicit stop.
    LiveEnded {
        session_id: SessionId,
        session: PreparedSession,
    },
    LiveCaptureError {
        task_id: TaskId,
        message: String,
    },
    ExportFinished {
        task_id: TaskId,
        message: String,
        is_error: bool,
    },
}
