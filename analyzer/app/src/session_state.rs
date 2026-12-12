use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use analyzer_core::{
    AnalysisSession, EntityAnchor, FrameId, FrameKind, InspectTarget, InspectView, LayerRole,
    PacketId, SignalingId, TransportId,
};

use crate::{
    AppEffect, DecodeGen, DecodeSummary, InspectorDataMode, InspectorTab, ListViewTab, SessionId,
    StageDataKind, TimelineAxisMode, TimelineCurveOverlay, TimelineDimension, TimelineModel,
    TimelineTypeFilter, TransportView, build_timeline_model, project_stage_data,
};

mod live;
mod navigation;
mod selection;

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

/// Pure headless analysis state for one open media stream or capture tab.
pub struct SessionState {
    pub id: SessionId,
    pub title: String,
    pub source_path: Option<PathBuf>,
    pub session: Arc<AnalysisSession>,
    pub selection: SelectionState,
    pub navigation: NavigationState,
    pub filter: FilterState,
    pub live: LiveState,
    pub transport_view: TransportView,

    pub expanded_frame: Option<FrameId>,
    pub expanded_packet: Option<PacketId>,
    pub expanded_transport: Option<TransportId>,
    pub expanded_signaling: Option<SignalingId>,
    pub timeline_model: TimelineModel,
    pub stage_data: StageDataKind,

    pub inspect_view: Option<Arc<InspectView>>,
    pub inspect_error: Option<String>,
    pub inspector_data_mode: InspectorDataMode,
    pub collapsed_paths: HashSet<(InspectTarget, String)>,
    pub watched_fields: Vec<String>,
    watch_overrides: HashMap<InspectTarget, Vec<(String, bool)>>,
    pub prev_watch_values: HashMap<String, String>,

    pub decode_gen: DecodeGen,
    pub pending_decode_frame: Option<FrameId>,
    pub decode_summary: Option<DecodeSummary>,

    pub list_tab: ListViewTab,
    pub inspector_tab: InspectorTab,
    pub timeline_axis: TimelineAxisMode,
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
        let anchor = first_frame
            .map(EntityAnchor::Frame)
            .unwrap_or(EntityAnchor::ContainerHeader);
        let selection = SelectionState::resolve(&session, anchor, LayerRole::CodecUnit);
        filter.update_cursor(selection.selected_frame);
        let mut state = Self {
            id,
            title,
            source_path,
            stage_data: project_stage_data(&session, anchor),
            session,
            live: LiveState::new(is_live),
            transport_view: TransportView::Full,
            selection,
            navigation: NavigationState::default(),
            filter,
            expanded_frame: None,
            expanded_packet: None,
            expanded_transport: None,
            expanded_signaling: None,
            timeline_model,
            inspect_view: None,
            inspect_error: None,
            inspector_data_mode: InspectorDataMode::Auto,
            collapsed_paths: HashSet::new(),
            watched_fields: Vec::new(),
            watch_overrides: HashMap::new(),
            prev_watch_values: HashMap::new(),
            decode_gen: DecodeGen(0),
            pending_decode_frame: None,
            decode_summary: None,
            list_tab: ListViewTab::MediaFrames,
            inspector_tab: InspectorTab::SyntaxHex,
            timeline_axis: TimelineAxisMode::IndexUniform,
            timeline_dimension: TimelineDimension::Frames,
            timeline_type_filter: TimelineTypeFilter::default(),
            timeline_curve: TimelineCurveOverlay::None,
        };
        state.refresh_inspect_view();
        let effects = state.request_selected_decode();
        (state, effects)
    }

    /// Invalidate outstanding work even when moving to a layer that has no video.
    pub(crate) fn request_selected_decode(&mut self) -> Vec<AppEffect> {
        let StageDataKind::Video { frame_id, .. } = self.stage_data else {
            if self.pending_decode_frame.take().is_some() || self.decode_summary.is_some() {
                self.decode_gen = self.decode_gen.next();
                self.decode_summary = None;
            }
            return Vec::new();
        };
        if self.pending_decode_frame == Some(frame_id)
            || self
                .decode_summary
                .as_ref()
                .is_some_and(|s| s.frame_id == frame_id)
        {
            return Vec::new();
        }
        self.decode_gen = self.decode_gen.next();
        self.decode_summary = None;
        self.pending_decode_frame = Some(frame_id);
        vec![AppEffect::DecodeFrame {
            session_id: self.id,
            frame_id,
            decode_gen: self.decode_gen,
        }]
    }

    pub fn apply_decode_summary(&mut self, summary: DecodeSummary) -> bool {
        if summary.session_id != self.id
            || summary.decode_gen != self.decode_gen
            || self.pending_decode_frame != Some(summary.frame_id)
        {
            return false;
        }
        self.pending_decode_frame = None;
        self.decode_summary = Some(summary);
        true
    }

    pub fn decoded_dimensions(&self) -> Option<(u32, u32)> {
        self.decode_summary
            .as_ref()
            .filter(|s| s.width > 0 && s.height > 0)
            .map(|s| (s.width, s.height))
    }
}
