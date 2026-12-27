use std::path::PathBuf;

use crate::{AnalysisView, TimelineItemCategory, ViewTarget};
use analyzer_core::{
    EntityAnchor, FrameId, InspectTarget, LiveProtocol, PacketId, SignalingId, TrackId, TransportId,
};
use wire_codec::{BitPos, NodeId};

use crate::session_state::PreparedSession;
use crate::types::{
    DecodeGen, DecodeSummary, FilterPreset, InspectorDataMode, InspectorTab, ListViewTab,
    OverlayState, ScrollRequest, SessionId, SyncLink, TaskId, TimelineAxisMode,
    TimelineCurveOverlay, TimelineDimension,
};

/// Intent dispatched by a view or keybinding into [`crate::WorkspaceEngine`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    // Session & File / Live I/O
    SwitchTab(SessionId),
    SwapComparison(SessionId),
    CloseTab(SessionId),
    OpenPaths(Vec<PathBuf>),
    OpenExample,
    Locate(crate::Location),
    DismissTimeRequest,
    CancelOpen(TaskId),
    RequestOpenFileDialog,
    ToggleLiveBar,
    StartLiveCapture {
        url: String,
        protocol: Option<LiveProtocol>,
        strip_transport: bool,
    },
    SetStripTransport(bool),
    ToggleLivePause,
    SetLiveFollow(bool),
    StopLiveCapture,

    // Workspace navigation
    SetEditingInput(bool),
    SetAnalysisView(AnalysisView),
    SelectMediaTrack(TrackId),
    /// A cross-view drill-down is a single Back step.
    OpenInView {
        view: AnalysisView,
        anchor: EntityAnchor,
    },
    TogglePositionMark,
    NextPositionMark,
    RecallPositionMark {
        session: SessionId,
        position: Box<crate::NavEntry>,
    },
    SetListTab(ListViewTab),
    /// Enter Timing from an explicit layer action in the source overview.
    BrowseRecords(ListViewTab),
    SetInspectorTab(InspectorTab),
    SetTimelineAxis(TimelineAxisMode),
    SetTimingMode(crate::TimingMode),
    ToggleRecordMap,
    SelectTimingField {
        frame: FrameId,
        field: crate::TimingField,
    },
    /// Select a service in the current audio record. None restores the default.
    SetAudioProgram(Option<analyzer_playback::AudioProgram>),
    SetAudioScope(crate::AudioScope),
    SetAudioPlot(crate::AudioPlot),
    SetAudioWindow(u32),
    SetSpectrumBin(Option<usize>),
    SetAudioSample(Option<usize>),
    /// Commit a channel and its sample together after checking decoded bounds.
    SetAudioCursor {
        channel: usize,
        sample: Option<usize>,
    },
    /// Follow one physical fragment of the evidence for a decoded sample.
    RevealAudioSource(analyzer_playback::AudioOrigin),
    RevealUnitSource(analyzer_playback::prediction::UnitOrigin),
    SetVideoComparison(Option<crate::VideoComparison>),
    SwapPinnedFrame {
        from: FrameId,
        pinned: FrameId,
    },
    SetReferenceScope(Option<crate::ReferenceScope>),
    FollowReference {
        from: FrameId,
        slot: crate::ReferenceSlot,
        /// Nearest visible luma sample, absent when opening just the picture.
        sample: Option<(u32, u32)>,
    },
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
    SelectAnalysis(analyzer_core::AnalysisKey),
    SelectPacketFrame {
        packet: PacketId,
        frame: FrameId,
    },
    StepFrame(isize),
    StepKeyframe {
        forward: bool,
    },
    StepProblem {
        forward: bool,
    },
    OpenProblemGroup {
        key: analyzer_core::DiagnosticGroupKey,
        issue: Option<analyzer_core::DiagnosticId>,
    },
    ClearProblemGroupFilter,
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
    /// Follow a rollback to its actual DTS field in a single history step.
    TraceDecodeTime(FrameId),
    TraceFrame {
        frame: FrameId,
        http: bool,
    },
    SetSyntaxScope(crate::SyntaxScope),
    RevealSyntaxField,
    FoldSyntaxRoots,
    ToggleSyntaxSource,
    ToggleSyntaxRecord,
    LeavePacket,
    OpenSyntaxAttachment {
        node: NodeId,
        index: usize,
    },
    LeaveSyntaxAttachment,
    /// Expand a packet across HTTP chunks, an MP4 sample group or a codec access unit.
    ExpandSyntaxNode(NodeId),
    MoveWithinTree {
        expand: bool,
    },
    StepSyntaxNode {
        forward: bool,
    },
    SelectBit(BitPos),
    SelectByteOffset(usize),
    SetByteDomain(crate::ByteDomain),
    SelectDisplayByte(usize),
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
    /// Show one track, or restore all tracks without clearing a record query.
    FilterToTrack(Option<TrackId>),
    ToggleQuickKeyframes,
    ToggleQuickErrors,
    ToggleQuickVideo,
    ToggleQuickAudio,
    ClearFilter,

    // Timeline selection & export
    SetFrameRange((usize, usize)),
    SelectTimeRange(i64, i64),
    ClearRange,
    RequestExportSlice,
    RequestExportReport,
}

/// Side effect emitted by [`crate::WorkspaceEngine`] for the platform adapter to perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEffect {
    DecodeFrame {
        action: Option<analyzer_core::presentation::DecodeActionId>,
        session_id: SessionId,
        frame_id: FrameId,
        decode_gen: DecodeGen,
    },
    OpenFileDialog,
    IndexTime {
        task_id: TaskId,
        target: Option<crate::TimeTarget>,
    },
    CancelOpen(TaskId),
    OpenFiles {
        task_id: TaskId,
        paths: Vec<PathBuf>,
    },
    StartLiveCapture {
        task_id: TaskId,
        url: String,
        protocol: Option<LiveProtocol>,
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
    FilePrefix {
        task_id: TaskId,
        title: String,
        path: PathBuf,
        total_bytes: usize,
        session: PreparedSession,
    },
    FilesOpened {
        task_id: TaskId,
        sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
        errors: Vec<crate::messages::Notice>,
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
        message: crate::messages::Notice,
    },
    ExportFinished {
        task_id: TaskId,
        message: crate::messages::Notice,
        is_error: bool,
    },
}
