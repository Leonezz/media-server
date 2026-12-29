use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use analyzer_core::{
    AnalysisEntity, AnalysisSession, EntityAnchor, FrameId, FrameKind, InspectTarget, InspectView,
    LayerRole, PacketId, SignalingId, TransportId, presentation::ActionKind,
};
use analyzer_playback::VideoSelection;

use crate::{
    AnalysisView, AppEffect, DecodeGen, DecodeSummary, InspectorDataMode, InspectorTab,
    ListViewTab, SessionId, StageDataKind, TimelineAxisMode, TimelineCurveOverlay,
    TimelineDimension, TimelineModel, TimelineTypeFilter, TransportView, VideoFocus,
    build_timeline_model, project_stage_data,
};

mod fields;
pub use fields::{FieldComparison, FieldPeer, FieldQuery, FieldReading};
mod inspection;
mod live;
mod locate;
pub use locate::{Location, TimeMatch, TimeTarget};
mod navigation;
mod selection;
mod unit;
pub use inspection::{PacketBranch, SyntaxLayer, SyntaxRow, SyntaxScope};
pub use unit::{UnitJob, UnitResult};

pub use live::{LiveSnapshotBase, LiveState};
pub use navigation::{FilterState, NavigationState};
pub use selection::SelectionState;

/// Initial loads and discontinuous or large updates are projected on a worker.
/// A small, verified append needs just the shared snapshot and the base revision.
#[derive(Debug, Clone)]
pub struct PreparedSession {
    session: Arc<AnalysisSession>,
    projection: Option<Box<PreparedProjection>>,
}

#[derive(Debug, Clone)]
struct PreparedProjection {
    timeline: TimelineModel,
    filter: FilterState,
}

impl PreparedProjection {
    fn build(session: &AnalysisSession, mut filter: FilterState) -> Self {
        filter.fill_rows(session, 0);
        Self {
            timeline: build_timeline_model(session),
            filter,
        }
    }
}

impl PreparedSession {
    pub fn new(session: AnalysisSession) -> Self {
        Self::from_arc(Arc::new(session))
    }

    pub fn from_arc(session: Arc<AnalysisSession>) -> Self {
        Self::full(session, FilterState::default())
    }

    fn full(session: Arc<AnalysisSession>, filter: FilterState) -> Self {
        Self {
            projection: Some(Box::new(PreparedProjection::build(&session, filter))),
            session,
        }
    }
}

/// A published recording may expose a complete prefix while its remaining
/// bytes are still being indexed. A cancelled prefix remains inspectable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileCoverage {
    pub task: Option<crate::TaskId>,
    pub total_bytes: usize,
}

/// Pure headless analysis state for one open media stream or capture tab.
pub struct SessionState {
    pub id: SessionId,
    pub title: String,
    pub source_path: Option<PathBuf>,
    pub coverage: Option<FileCoverage>,
    pub requested_time: Option<TimeTarget>,
    pub session: Arc<AnalysisSession>,
    pub selection: SelectionState,
    pub analysis_view: AnalysisView,
    pub video_focus: VideoFocus,
    pub audio_focus: crate::AudioFocus,
    pub aligned_from: Option<FrameId>,
    pub navigation: NavigationState,
    pub filter: FilterState,
    pub live: LiveState,
    pub transport_view: TransportView,
    pub export_status: Option<(crate::messages::Notice, bool)>,

    pub expanded_frame: Option<FrameId>,
    pub expanded_packet: Option<PacketId>,
    pub expanded_transport: Option<TransportId>,
    pub expanded_signaling: Option<SignalingId>,
    pub timeline_model: TimelineModel,
    pub stage_data: StageDataKind,

    pub inspect_view: Option<Arc<InspectView>>,
    pub packet_branch: Option<PacketBranch>,
    attachments: Vec<inspection::AttachmentParent>,
    pub(crate) playback: analyzer_playback::Playback,
    unit_request: Option<unit::UnitRequest>,
    unit_failure: Option<unit::UnitFailure>,
    pub syntax_scope: SyntaxScope,
    pub byte_domain: Option<crate::ByteDomain>,
    pub inspect_error: Option<String>,
    pub inspector_data_mode: InspectorDataMode,
    pub source_folded: bool,
    pub record_folded: bool,
    expanded_paths: HashSet<(InspectTarget, String)>,
    pub watched_fields: Vec<String>,
    watch_overrides: HashMap<InspectTarget, Vec<(String, bool)>>,
    pub prev_watch_values: HashMap<String, String>,

    pub decode_selection: VideoSelection,
    pub decode_gen: DecodeGen,
    pub pending_decode_frame: Option<FrameId>,
    pub decode_summary: Option<DecodeSummary>,
    // The analysis itself belongs to the platform cache, just like video pixels.
    decoded_audio_frame: Option<FrameId>,

    pub list_tab: ListViewTab,
    pub inspector_tab: InspectorTab,
    pub problem_group_filter: Option<analyzer_core::DiagnosticGroupKey>,
    pub timeline_axis: TimelineAxisMode,
    pub timing_mode: crate::TimingMode,
    pub record_map_open: bool,
    pub timeline_dimension: TimelineDimension,
    pub timeline_type_filter: TimelineTypeFilter,
    pub timeline_curve: TimelineCurveOverlay,
}

impl SessionState {
    pub fn new(
        id: SessionId,
        title: String,
        source_path: Option<PathBuf>,
        is_live: bool,
        session: AnalysisSession,
    ) -> (Self, Vec<AppEffect>) {
        Self::from_prepared(
            id,
            title,
            source_path,
            is_live,
            PreparedSession::new(session),
        )
    }

    pub(crate) fn from_prepared(
        id: SessionId,
        title: String,
        source_path: Option<PathBuf>,
        is_live: bool,
        prepared: PreparedSession,
    ) -> (Self, Vec<AppEffect>) {
        let PreparedSession {
            session,
            projection,
        } = prepared;
        let PreparedProjection {
            timeline: timeline_model,
            mut filter,
        } = projection.map_or_else(
            || PreparedProjection::build(&session, FilterState::default()),
            |p| *p,
        );
        let first_frame = if is_live {
            filter.tail()
        } else {
            session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .or_else(|| session.frames.first())
                .map(|f| f.id)
        };
        let boxes_only = session.format.layout() == analyzer_core::RecordLayout::Samples
            && first_frame.is_none()
            && !session.packets.is_empty();
        let anchor = if boxes_only {
            EntityAnchor::Packet(
                session
                    .diagnostics
                    .iter()
                    .find_map(|d| d.packet_id)
                    .unwrap_or(PacketId(0)),
            )
        } else {
            first_frame
                .map(EntityAnchor::Frame)
                .unwrap_or(EntityAnchor::ContainerHeader)
        };
        let selection = SelectionState::resolve(&session, anchor, LayerRole::CodecUnit);
        filter.update_cursor(selection.selected_frame);
        let timeline_dimension = if !timeline_model.presentation.is_empty() || is_live {
            TimelineDimension::Time
        } else if session.frames.is_empty() && !session.packets.is_empty() {
            TimelineDimension::Packets
        } else {
            TimelineDimension::Frames
        };
        let mut state = Self {
            id,
            title,
            source_path,
            coverage: None,
            requested_time: None,
            stage_data: Self::selected_stage(Default::default(), &session, &selection),
            session,
            live: LiveState::new(is_live),
            transport_view: TransportView::Full,
            export_status: None,
            selection,
            analysis_view: AnalysisView::Overview,
            video_focus: VideoFocus::default(),
            audio_focus: crate::AudioFocus::default(),
            aligned_from: None,
            navigation: NavigationState::default(),
            filter,
            expanded_frame: None,
            expanded_packet: None,
            expanded_transport: None,
            expanded_signaling: None,
            timeline_model,
            inspect_view: None,
            packet_branch: None,
            attachments: Vec::new(),
            playback: Default::default(),
            unit_request: None,
            unit_failure: None,
            syntax_scope: SyntaxScope::default(),
            byte_domain: None,
            inspect_error: None,
            inspector_data_mode: InspectorDataMode::Auto,
            expanded_paths: HashSet::new(),
            source_folded: false,
            record_folded: false,
            watched_fields: Vec::new(),
            watch_overrides: HashMap::new(),
            prev_watch_values: HashMap::new(),
            decode_selection: VideoSelection::Default,
            decode_gen: DecodeGen(0),
            pending_decode_frame: None,
            decode_summary: None,
            decoded_audio_frame: None,
            list_tab: if boxes_only {
                ListViewTab::Packets
            } else {
                ListViewTab::MediaFrames
            },
            inspector_tab: InspectorTab::SyntaxHex,
            problem_group_filter: None,
            timeline_axis: TimelineAxisMode::Decode,
            timing_mode: crate::TimingMode::default(),
            record_map_open: true,
            timeline_dimension,
            timeline_type_filter: TimelineTypeFilter::default(),
            timeline_curve: TimelineCurveOverlay::None,
        };
        state.refresh_inspect_view();
        let effects = state.request_selected_decode();
        (state, effects)
    }

    /// Rebuild localized presentation for the existing anchor. In particular a
    /// language change must not move the selection or invalidate pending decode.
    pub fn refresh_stage_data(&mut self) {
        self.stage_data = Self::selected_stage(self.playback, &self.session, &self.selection);
    }

    fn selected_stage(
        playback: analyzer_playback::Playback,
        session: &AnalysisSession,
        selection: &SelectionState,
    ) -> StageDataKind {
        let mut stage = project_stage_data(playback, session, selection.stage_anchor());
        // The trigger owns navigation and decode requests. The displayed
        // picture may have been reconstructed in a different GOP.
        if let StageDataKind::Video { frame_id, meta } = &mut stage
            && let Some(source) =
                Self::video_selection(session, selection.analysis, selection.anchor, *frame_id)
                    .producer(session, *frame_id)
            && source.record != *frame_id
            && let Some(frame) = session.frame(source.record)
        {
            meta.kind_badge = crate::frame_badge(session, frame);
            meta.gop_index = frame.gop_index;
        }
        stage
    }

    /// A single generation covers the selected medium. Switching away invalidates
    /// pending work, including transitions to metadata or a different kind of frame.
    pub(crate) fn request_selected_decode(&mut self) -> Vec<AppEffect> {
        let target = match self.stage_data {
            StageDataKind::Video { frame_id, .. } | StageDataKind::Audio { frame_id, .. } => {
                Some(frame_id)
            }
            _ => None,
        };
        let requested = self
            .pending_decode_frame
            .or(self.decoded_audio_frame)
            .or_else(|| self.decode_summary.as_ref().map(|s| s.frame_id));
        let selection = match self.stage_data {
            StageDataKind::Video { frame_id, .. } => Self::video_selection(
                &self.session,
                self.selection.analysis,
                self.selection.anchor,
                frame_id,
            ),
            _ => VideoSelection::Default,
        };
        if target == requested && selection == self.decode_selection {
            return Vec::new();
        }
        self.decode_selection = selection;
        self.decode_gen = self.decode_gen.next();
        self.decode_summary = None;
        self.decoded_audio_frame = None;
        self.pending_decode_frame = target;
        let Some(frame_id) = target else {
            return Vec::new();
        };
        vec![AppEffect::DecodeFrame {
            selection,
            session_id: self.id,
            frame_id,
            decode_gen: self.decode_gen,
        }]
    }

    pub(crate) fn video_selection(
        session: &AnalysisSession,
        analysis: Option<analyzer_core::AnalysisKey>,
        anchor: EntityAnchor,
        frame: FrameId,
    ) -> VideoSelection {
        let graph = session.presentation();
        // The byte anchor of several display events can be the same unit.
        // Only a deliberate unit selection may use its owning action.
        let action = match analysis.map(|key| key.entity) {
            Some(AnalysisEntity::Picture(id)) => return VideoSelection::Picture(id),
            Some(AnalysisEntity::Display(id)) => return VideoSelection::Display(id),
            Some(AnalysisEntity::Action(id)) => graph.action(id),
            _ => match anchor {
                EntityAnchor::SubUnit(id) => graph.action_for_unit(id).filter(|owner| {
                    owner.record == frame
                        && !matches!(owner.kind, ActionKind::Configure(_))
                        && ((matches!(owner.kind, ActionKind::Reconstruct(_))
                            && owner.display.is_none())
                            || graph.actions_for_record(frame).any(|a| {
                                a.id != owner.id && !matches!(a.kind, ActionKind::Configure(_))
                            })
                            || graph.displays_for_action(owner.id).nth(1).is_some())
                }),
                _ => None,
            },
        };
        match action {
            Some(action) => match action.kind {
                ActionKind::Reconstruct(id) if action.display.is_none() => {
                    VideoSelection::Picture(id)
                }
                _ => VideoSelection::Action(action.id),
            },
            None => VideoSelection::for_record(session, frame),
        }
    }

    pub fn apply_decode_summary(&mut self, summary: DecodeSummary) -> bool {
        if summary.session_id != self.id
            || summary.decode_gen != self.decode_gen
            || self.pending_decode_frame != Some(summary.frame_id)
            || !matches!(self.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == summary.frame_id)
        {
            return false;
        }
        self.pending_decode_frame = None;
        self.decode_summary = Some(summary);
        true
    }

    pub(crate) fn apply_audio_decoded(&mut self, frame_id: FrameId, decode_gen: DecodeGen) {
        if self.decode_gen == decode_gen
            && self.pending_decode_frame == Some(frame_id)
            && matches!(self.stage_data, StageDataKind::Audio { frame_id: selected, .. } if selected == frame_id)
        {
            self.pending_decode_frame = None;
            self.decoded_audio_frame = Some(frame_id);
        }
    }

    pub fn decoded_dimensions(&self) -> Option<(u32, u32)> {
        self.decode_summary
            .as_ref()
            .filter(|s| s.width > 0 && s.height > 0)
            .map(|s| (s.width, s.height))
    }
}
