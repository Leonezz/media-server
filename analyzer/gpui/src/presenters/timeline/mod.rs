pub mod unified_canvas_lane;

pub use unified_canvas_lane::UnifiedCanvasLane;

use crate::{
    design::colors,
    stores::{ViewRevision, viewport::append_timeline_item},
};
use analyzer_app::{AppCommand, SessionState, TimelineDimension, TimelineItem, TimelineTypeFilter};
use analyzer_core::{DiagnosticSeverity, FrameId};
use gpui::{AnyElement, App, IntoElement, Window};
use gpui::{
    Bounds, InteractiveElement, MouseButton, ParentElement, Styled, canvas, div, fill, point, px,
    size,
};
use std::{cell::Cell, rc::Rc};

use crate::{
    components::slots::LaneHeightSpec,
    presenters::style::VisualStyleResolver,
    stores::{AppServices, ViewportStore},
};

/// Shared read-only context supplied to every registered [`TimelineLanePresenter`].
pub struct TimelineLaneContext<'a> {
    pub services: &'a AppServices,
    pub layout: &'a Rc<TimelineLayout>,
    pub pictures: &'a std::collections::HashMap<FrameId, Option<std::sync::Arc<gpui::RenderImage>>>,
    pub audio:
        &'a std::collections::HashMap<FrameId, Option<analyzer_runtime::waveforms::Envelope>>,
    pub tab: &'a SessionState,
    pub viewport: &'a ViewportStore,
    pub selected_idx: Option<usize>,
    pub hover_idx: Option<usize>,
    pub style: &'a VisualStyleResolver,
    pub mark_range: Option<(usize, usize)>,
}

/// Extensible timeline lane rendered inside [`crate::components::slots::LaneSlot`].
pub trait TimelineLanePresenter: Send + Sync {
    #[allow(dead_code)]
    fn key(&self) -> &'static str;
    fn height(&self) -> LaneHeightSpec;
    fn top_divider(&self) -> bool {
        false
    }
    fn is_visible(&self, ctx: &TimelineLaneContext<'_>) -> bool;
    fn render(&self, ctx: &TimelineLaneContext<'_>, window: &mut Window, cx: &App) -> AnyElement;
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct LayoutKey {
    revision: ViewRevision,
    dimension: TimelineDimension,
    categories: TimelineTypeFilter,
}

impl LayoutKey {
    fn new(tab: &SessionState) -> Self {
        Self {
            revision: ViewRevision::new(tab),
            dimension: tab.timeline_dimension,
            categories: tab.timeline_type_filter,
        }
    }
}

fn severity_color(severity: DiagnosticSeverity) -> gpui::Hsla {
    match severity {
        DiagnosticSeverity::Error => colors::danger(),
        DiagnosticSeverity::Warning => colors::warning(),
        DiagnosticSeverity::Info => colors::config(),
    }
}

const MAX_BINS: usize = 512;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Bin {
    peak: usize,
    severity: Option<DiagnosticSeverity>,
    key: bool,
}

impl Bin {
    fn merge(&mut self, other: Self) {
        self.peak = self.peak.max(other.peak);
        self.severity = self.severity.into_iter().chain(other.severity).min();
        self.key |= other.key;
    }
}

/// Geometry and membership change only when the analysis or filters change.
/// Pointers, playhead and overlays reuse the same ordered rows and hit-test spans.
#[derive(Clone)]
pub struct TimelineLayout {
    key: LayoutKey,
    scanned: usize,
    rows_per_bin: usize,
    pub rows: Vec<usize>,
    filtered_packets: std::collections::HashMap<usize, TimelineItem>,
    pub spans: Vec<(f32, f32)>,
    pub total_width: f32,
    pub max_bytes: usize,
    bins: Vec<Bin>,
}

fn raw_items(tab: &SessionState) -> &[TimelineItem] {
    match tab.timeline_dimension {
        TimelineDimension::Frames | TimelineDimension::Time => &tab.timeline_model.frame_items,
        TimelineDimension::Packets => &tab.timeline_model.packet_items,
    }
}

impl TimelineLayout {
    pub fn cached(cache: &mut Option<Rc<Self>>, tab: &SessionState) -> Rc<Self> {
        let key = LayoutKey::new(tab);
        if let Some(layout) = cache
            && layout.key == key
        {
            return layout.clone();
        }
        let raw = raw_items(tab);
        if let Some(layout) = cache
            && layout.key.revision.can_append_to(tab)
            && !layout.mode_changed(tab)
            && layout.scanned <= raw.len()
        {
            // Mouse/paint callbacks only retain weak references. The previous
            // frame therefore does not force a full clone of the index here.
            let updated = Rc::make_mut(layout);
            updated.key = key;
            updated.extend(tab, raw);
            return layout.clone();
        }
        let mut layout = Self {
            key,
            scanned: 0,
            rows_per_bin: 1,
            rows: Vec::new(),
            filtered_packets: Default::default(),
            spans: Vec::new(),
            total_width: 0.,
            max_bytes: 1,
            bins: Vec::new(),
        };
        layout.extend(tab, raw);
        let layout = Rc::new(layout);
        *cache = Some(layout.clone());
        layout
    }

    fn extend(&mut self, tab: &SessionState, raw: &[TimelineItem]) {
        for (i, item) in raw.iter().enumerate().skip(self.scanned) {
            let Some(item) = tab.visible_timeline_item(item) else {
                continue;
            };
            self.push_overview(&item);
            self.rows.push(i);
            self.total_width = append_timeline_item(&mut self.spans, item.category);
            self.max_bytes = self.max_bytes.max(item.byte_len);
            if let std::borrow::Cow::Owned(representative) = item {
                self.filtered_packets.insert(i, representative);
            }
        }
        self.scanned = raw.len();
    }

    // Power-of-two bin widths keep the old boundaries stable as the recording
    // grows. Only merge adjacent bins when the entire overview fills up.
    fn push_overview(&mut self, item: &TimelineItem) {
        let row = self.rows.len();
        if row == MAX_BINS * self.rows_per_bin {
            for i in 0..MAX_BINS / 2 {
                let mut bin = self.bins[2 * i];
                bin.merge(self.bins[2 * i + 1]);
                self.bins[i] = bin;
            }
            self.bins.truncate(MAX_BINS / 2);
            self.rows_per_bin *= 2;
        }
        if row.is_multiple_of(self.rows_per_bin) {
            self.bins.push(Bin::default());
        }
        self.bins.last_mut().unwrap().merge(Bin {
            peak: item.byte_len,
            severity: item.severity,
            key: item.is_keyframe,
        });
    }

    fn matches(&self, tab: &SessionState) -> bool {
        self.key == LayoutKey::new(tab)
    }

    pub fn item<'a>(&'a self, tab: &'a SessionState, row: usize) -> Option<&'a TimelineItem> {
        let index = *self.rows.get(row)?;
        self.filtered_packets
            .get(&index)
            .or_else(|| raw_items(tab).get(index))
    }

    pub fn mode_changed(&self, tab: &SessionState) -> bool {
        self.key.dimension != tab.timeline_dimension
            || self.key.categories != tab.timeline_type_filter
    }

    /// Explicit packet selections can be standalone or one fragment of a frame.
    /// A hidden packet must not silently jump to a different fragment.
    pub fn selected_position(&self, tab: &SessionState) -> Option<usize> {
        if self.key.dimension == TimelineDimension::Packets
            && let Some(id) = tab.inspected_packet()
        {
            return self.rows.binary_search(&(id.0 as usize)).ok();
        }
        self.frame_position(tab, tab.inspected_frame()?)
    }

    pub fn frame_position(&self, tab: &SessionState, fid: FrameId) -> Option<usize> {
        let locate = |idx| self.rows.binary_search(&idx).ok();
        match self.key.dimension {
            TimelineDimension::Frames | TimelineDimension::Time => locate(fid.0 as usize),
            TimelineDimension::Packets => tab
                .inspected_packet()
                .filter(|_| tab.inspected_frame() == Some(fid))
                .and_then(|id| locate(id.0 as usize))
                .or_else(|| {
                    tab.session
                        .frame(fid)?
                        .packet_ids
                        .iter()
                        .find_map(|id| locate(id.0 as usize))
                }),
        }
    }

    pub fn visible(&self, scroll: f32, width: f32) -> std::ops::Range<usize> {
        let start = self.spans.partition_point(|&(_, right)| right < scroll);
        let end = self
            .spans
            .partition_point(|&(left, _)| left <= scroll + width);
        start..end
    }

    /// Invert the viewport transform for both the overview and the canvas.
    /// Scaling a recording never rewrites its cached card spans.
    pub fn viewport_rows(&self, vp: &ViewportStore) -> std::ops::Range<usize> {
        let width = f32::from(vp.timeline_bounds.get().size.width);
        self.visible(
            vp.timeline_scroll(self.total_width) / vp.timeline_zoom,
            width / vp.timeline_zoom,
        )
    }

    /// Index overview. Each bin preserves peak severity and keyframes regardless of zoom.
    pub fn overview(
        self: &Rc<Self>,
        services: &AppServices,
        vp: &ViewportStore,
        selected: Option<usize>,
    ) -> impl IntoElement + use<> {
        let layout = Rc::downgrade(self);
        let click_layout = layout.clone();
        let services = services.clone();
        let bounds = Rc::new(Cell::new(Bounds::<gpui::Pixels>::default()));
        let click_bounds = bounds.clone();
        let window_rows = self.viewport_rows(vp);
        div()
            .w_full()
            .h(px(15.))
            .flex_shrink_0()
            .bg(colors::bg_canvas())
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                let Some(click_layout) = click_layout.upgrade() else {
                    return;
                };
                let area = click_bounds.get();
                let w = f32::from(area.size.width);
                if w <= 0. || click_layout.rows.is_empty() {
                    return;
                }
                let ratio = (f32::from(ev.position.x - area.origin.x) / w).clamp(0., 1.);
                let row = ((ratio * click_layout.rows.len() as f32) as usize)
                    .min(click_layout.rows.len() - 1);
                let tab = services.engine.read(cx).active_tab();
                if !click_layout.matches(tab) {
                    return;
                }
                if let Some(anchor) = click_layout.item(tab, row).map(|item| item.anchor) {
                    services.viewport.update(cx, |vp, cx| {
                        vp.center_timeline_item(click_layout.spans[row], click_layout.total_width);
                        cx.notify();
                    });
                    services.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
                }
            })
            .child(
                canvas(
                    move |area, _, _| bounds.set(area),
                    move |area, _, window, _| {
                        let Some(layout) = layout.upgrade() else {
                            return;
                        };
                        if layout.bins.is_empty() {
                            return;
                        }
                        let width = f32::from(area.size.width);
                        let unit = width / layout.rows.len() as f32;
                        let dx = unit * layout.rows_per_bin as f32;
                        let height = f32::from(area.size.height);
                        for (i, bin) in layout.bins.iter().enumerate() {
                            let bin_width = dx.min(width - i as f32 * dx);
                            let h = (bin.peak as f32 / layout.max_bytes as f32).sqrt()
                                * (height - 3.).max(0.)
                                + 2.;
                            let color = if let Some(severity) = bin.severity {
                                severity_color(severity)
                            } else if bin.key {
                                colors::keyframe()
                            } else {
                                colors::text_muted()
                            };
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(
                                        area.origin.x + px(i as f32 * dx),
                                        area.origin.y + px(height - h),
                                    ),
                                    size(px((bin_width - 0.5).max(0.5).min(bin_width)), px(h)),
                                ),
                                color,
                            ));
                        }
                        let w = (unit * window_rows.len() as f32).max(3.).min(width);
                        let x = (window_rows.start as f32 * unit).min(width - w);
                        window.paint_quad(fill(
                            Bounds::new(
                                point(area.origin.x + px(x), area.origin.y),
                                size(px(w), px(2.)),
                            ),
                            colors::field(),
                        ));
                        if let Some(row) = selected {
                            let x =
                                ((row as f32 + 0.5) * unit - 1.).clamp(0., (width - 2.).max(0.));
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(area.origin.x + px(x), area.origin.y),
                                    size(px(2.), px(height)),
                                ),
                                colors::text_primary(),
                            ));
                        }
                    },
                )
                .size_full(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_inputs::{TrackKind, demo};

    #[test]
    fn overview_and_viewport_use_filtered_rows_and_invalidate_on_session_change() {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let audio = session
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .unwrap()
            .id;
        let (mut tab, _) =
            SessionState::new(SessionId(1), session.name.clone(), None, false, session);
        let mut cache = None;
        let original = TimelineLayout::cached(&mut cache, &tab);
        assert!(Rc::ptr_eq(
            &original,
            &TimelineLayout::cached(&mut cache, &tab)
        ));
        assert!(
            original
                .bins
                .iter()
                .any(|bin| bin.severity == Some(DiagnosticSeverity::Error))
        );
        assert!(original.bins.iter().any(|bin| bin.key));
        let last = tab.session.frames.last().unwrap().id;
        let pos = original.frame_position(&tab, last).unwrap();
        assert!(
            original
                .visible(original.total_width - 200., 200.)
                .contains(&pos)
        );
        assert!(!original.visible(0., 200.).contains(&pos));
        tab.toggle_track_filter(audio);
        let filtered = TimelineLayout::cached(&mut cache, &tab);
        assert!(filtered.rows.len() < original.rows.len());
        assert_eq!(filtered.rows.len(), tab.filter.visible_frame_ids.len());
        tab.timeline_dimension = TimelineDimension::Packets;
        let packets = TimelineLayout::cached(&mut cache, &tab);
        assert!(!Rc::ptr_eq(&filtered, &packets));
        tab.id = SessionId(2);
        assert!(!Rc::ptr_eq(
            &packets,
            &TimelineLayout::cached(&mut cache, &tab)
        ));
    }

    #[test]
    fn locating_frames_and_packets_respects_filters_and_reuses_geometry_across_zoom() {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let mut cache = None;
        let layout = TimelineLayout::cached(&mut cache, &tab);
        let frame = &tab.session.frames[tab.session.frames.len() / 2];
        let packet = frame.packet_ids[0];
        tab.selection.selected_frame = Some(frame.id);
        tab.selection.selected_packet = None;
        let selected = layout.selected_position(&tab).unwrap();
        let mut vp = ViewportStore::default();
        vp.timeline_bounds.set(Bounds::new(
            point(px(30.), px(15.)),
            size(px(220.), px(60.)),
        ));
        vp.center_timeline_item(layout.spans[selected], layout.total_width);
        for zoom in [0.5, 1., 2.5] {
            vp.zoom_timeline(zoom, Some(layout.spans[selected]), layout.total_width);
            assert!(Rc::ptr_eq(
                &layout,
                &TimelineLayout::cached(&mut cache, &tab)
            ));
            assert!(layout.viewport_rows(&vp).contains(&selected));
            assert_eq!(
                vp.hit_test_timeline_items(
                    &layout.spans,
                    layout.total_width,
                    point(px(140.), px(40.))
                ),
                Some(selected)
            );
        }
        let frames = layout.viewport_rows(&vp);
        assert!(frames.len() < layout.rows.len());

        tab.timeline_dimension = TimelineDimension::Packets;
        assert!(layout.mode_changed(&tab));
        let packets = TimelineLayout::cached(&mut cache, &tab);
        let row = packets.selected_position(&tab).unwrap();
        assert_eq!(packets.item(&tab, row).unwrap().packet_id, Some(packet));
        tab.selection.selected_frame = None;
        tab.selection.selected_packet = Some(packet);
        assert_eq!(packets.selected_position(&tab), Some(row));
        let category = packets.item(&tab, row).unwrap().category;
        tab.timeline_type_filter.toggle(category);
        assert!(packets.mode_changed(&tab));
        let filtered = TimelineLayout::cached(&mut cache, &tab);
        assert_eq!(filtered.selected_position(&tab), None);
    }

    #[test]
    fn growing_overview_preserves_peak_errors_and_keys_including_partial_tail() {
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut tab, _) =
            SessionState::new(SessionId(1), session.name.clone(), None, false, session);
        let template = tab.timeline_model.frame_items[0].clone();
        tab.timeline_model.frame_items.clear();
        let mut layout = Rc::unwrap_or_clone(TimelineLayout::cached(&mut None, &tab));
        let mut raw = Vec::new();
        for i in 0..(MAX_BINS * 4 + 3) {
            let mut item = template.clone();
            item.byte_len = i % 61;
            item.severity = if i % 67 == 0 {
                Some(DiagnosticSeverity::Error)
            } else if i % 11 == 0 {
                Some(DiagnosticSeverity::Warning)
            } else if i % 17 == 0 {
                Some(DiagnosticSeverity::Info)
            } else {
                None
            };
            item.is_keyframe = i % 23 == 0;
            raw.push(item);
            layout.extend(&tab, &raw);
            assert!(layout.bins.len() <= MAX_BINS);
        }
        assert_eq!(layout.rows.len(), raw.len());
        assert_eq!(layout.spans.len(), raw.len());
        assert_eq!(layout.max_bytes, 60);
        assert_eq!(layout.rows_per_bin, 8);
        assert_eq!(layout.bins.len(), raw.len().div_ceil(8));
        for (items, bin) in raw.chunks(layout.rows_per_bin).zip(&layout.bins) {
            assert_eq!(
                bin.peak,
                items.iter().map(|item| item.byte_len).max().unwrap()
            );
            assert_eq!(bin.key, items.iter().any(|item| item.is_keyframe));
            assert_eq!(
                bin.severity,
                items.iter().filter_map(|item| item.severity).min()
            );
        }
    }

    #[test]
    fn live_frame_and_packet_layouts_append_in_place_and_match_a_rebuild() {
        use std::sync::Arc;

        use analyzer_app::{AppEffect, AppEvent, PreparedSession, WorkspaceEngine};
        use analyzer_inputs::{ByteSource, FrameKind, SessionBuilder, SessionOrigin, ingest};

        for dimension in [TimelineDimension::Frames, TimelineDimension::Packets] {
            let raw = demo::build_demo_flv_bytes();
            let recording =
                analyzer_inputs::Inputs::from_bytes("demo.flv", raw.clone(), None).unwrap();
            let cuts: Vec<_> = recording
                .frames
                .iter()
                .filter(|f| f.kind == FrameKind::Audio)
                .take(2)
                .map(|f| f.byte_range.end + 4)
                .collect();
            let audio = recording
                .tracks
                .iter()
                .find(|t| t.kind == TrackKind::Audio)
                .unwrap()
                .id;
            let (mut engine, _) = WorkspaceEngine::new(vec![("demo".into(), None, recording)]);
            let effects = engine.reduce(AppCommand::StartLiveCapture {
                url: "http://localhost/live.flv".into(),
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                strip_transport: false,
            });
            let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
                panic!()
            };
            let mut builder =
                SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Reconstructed);
            let mut snapshot = |end| {
                let source = ByteSource::from_bytes("live.flv", raw.slice(..end));
                let mut draft = ingest::flv::ingest_flv(&source).unwrap();
                builder.snapshot_appended(source, &mut draft).unwrap()
            };
            engine.apply_event(AppEvent::LiveSessionStarted {
                task_id,
                title: "live".into(),
                session: PreparedSession::new(snapshot(cuts[0])),
            });
            engine.reduce(AppCommand::ToggleTrackFilter(audio));
            engine.reduce(AppCommand::SetTimelineDimension(dimension));
            let mut cache = None;
            let initial = TimelineLayout::cached(&mut cache, engine.active_tab());
            let before = initial.rows.len();
            drop(initial);
            let layout = Rc::make_mut(cache.as_mut().unwrap());
            layout.rows.reserve(128);
            let buffer = layout.rows.as_ptr();
            let old_callback = Rc::downgrade(cache.as_ref().unwrap());

            // Several snapshots arrive while another tab is in the foreground.
            let session_id = engine.active_tab;
            engine.reduce(AppCommand::SwitchTab(engine.tabs[0].id));
            for end in [cuts[1], raw.len()] {
                let session = engine
                    .tab_by_id(session_id)
                    .unwrap()
                    .live_snapshot_base()
                    .prepare(Arc::new(snapshot(end)));
                engine.apply_event(AppEvent::LiveSnapshot {
                    session_id,
                    session,
                });
            }
            engine.reduce(AppCommand::SwitchTab(session_id));
            let tab = engine.active_tab();
            assert!(cache.as_ref().unwrap().key.revision.can_append_to(tab));
            let appended = TimelineLayout::cached(&mut cache, tab);
            assert!(old_callback.upgrade().is_none());
            assert_eq!(buffer, appended.rows.as_ptr());
            assert!(appended.rows.len() > before);
            let fresh = TimelineLayout::cached(&mut None, tab);
            assert_eq!(fresh.rows, appended.rows);
            assert_eq!(fresh.spans, appended.spans);
            assert_eq!(fresh.bins, appended.bins);
            assert_eq!(fresh.total_width, appended.total_width);
            assert_eq!(fresh.max_bytes, appended.max_bytes);
            engine.reduce(AppCommand::ToggleTrackFilter(audio));
            assert!(!appended.key.revision.can_append_to(engine.active_tab()));
        }
    }
}
