pub mod unified_canvas_lane;

pub use unified_canvas_lane::UnifiedCanvasLane;

use crate::{stores::compute_timeline_layout, theme::colors};
use analyzer_app::{AppCommand, SessionState, TimelineDimension, TimelineItem, TimelineTypeFilter};
use analyzer_core::{FrameId, SourceId};
use gpui::{AnyElement, App, IntoElement, Window};
use gpui::{
    Bounds, InteractiveElement, MouseButton, ParentElement, Styled, canvas, div, fill, point, px,
    size,
};
use std::{cell::Cell, rc::Rc};

use crate::{
    presenters::style::VisualStyleResolver,
    slots::LaneHeightSpec,
    stores::{AppServices, EngineStore, ViewportStore},
};

/// Shared read-only context supplied to every registered Zone 1 [`TimelineLanePresenter`].
pub struct TimelineLaneContext<'a> {
    pub services: &'a AppServices,
    pub layout: &'a Rc<TimelineLayout>,
    pub engine_store: &'a EngineStore,
    pub tab: &'a SessionState,
    pub viewport: &'a ViewportStore,
    pub style: &'a VisualStyleResolver,
    pub mark_range: Option<(usize, usize)>,
}

/// Extensible Zone 1 Timeline lane rendered inside [`crate::slots::LaneSlot`].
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
    session: analyzer_app::SessionId,
    source: SourceId,
    revision: u64,
    filter_revision: u64,
    dimension: TimelineDimension,
    categories: TimelineTypeFilter,
}

impl LayoutKey {
    fn new(tab: &SessionState) -> Self {
        Self {
            session: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            filter_revision: tab.filter.revision,
            dimension: tab.timeline_dimension,
            categories: tab.timeline_type_filter,
        }
    }
}

#[derive(Default)]
struct Bin {
    peak: usize,
    issue: bool,
    key: bool,
}

/// Geometry and membership change only when the analysis or filters change.
/// Pointers, playhead and overlays reuse the same ordered rows and hit-test spans.
pub struct TimelineLayout {
    key: LayoutKey,
    pub rows: Vec<usize>,
    pub spans: Vec<(f32, f32)>,
    pub total_width: f32,
    pub max_bytes: usize,
    bins: Vec<Bin>,
}

fn raw_items(tab: &SessionState) -> &[TimelineItem] {
    match tab.timeline_dimension {
        TimelineDimension::Frames => &tab.timeline_model.frame_items,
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
        let rows: Vec<_> = raw
            .iter()
            .enumerate()
            .filter_map(|(i, item)| tab.timeline_item_visible(item).then_some(i))
            .collect();
        let items: Vec<_> = rows.iter().map(|&i| &raw[i]).collect();
        let (spans, total_width) = compute_timeline_layout(&items);
        let max_bytes = items.iter().map(|i| i.byte_len).max().unwrap_or(1).max(1);
        let mut bins = Vec::new();
        bins.resize_with(rows.len().min(512), Bin::default);
        for (i, item) in items.iter().enumerate() {
            let bucket = i * bins.len() / rows.len();
            let bin = &mut bins[bucket];
            bin.peak = bin.peak.max(item.byte_len);
            bin.issue |= item.has_issue;
            bin.key |= item.is_keyframe;
        }
        let layout = Rc::new(Self {
            key,
            rows,
            spans,
            total_width,
            max_bytes,
            bins,
        });
        *cache = Some(layout.clone());
        layout
    }

    pub fn item<'a>(&self, tab: &'a SessionState, row: usize) -> Option<&'a TimelineItem> {
        raw_items(tab).get(*self.rows.get(row)?)
    }

    pub fn frame_position(&self, tab: &SessionState, fid: FrameId) -> Option<usize> {
        let locate = |idx| self.rows.binary_search(&idx).ok();
        match self.key.dimension {
            TimelineDimension::Frames => locate(fid.0 as usize),
            TimelineDimension::Packets => tab
                .selection
                .selected_packet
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

    /// Index overview. Each bin preserves errors and keyframes regardless of zoom.
    pub fn overview(
        self: &Rc<Self>,
        services: &AppServices,
        vp: &ViewportStore,
    ) -> impl IntoElement + use<> {
        let layout = self.clone();
        let click_layout = self.clone();
        let services = services.clone();
        let bounds = Rc::new(Cell::new(Bounds::<gpui::Pixels>::default()));
        let click_bounds = bounds.clone();
        let vw = f32::from(vp.timeline_bounds.get().size.width);
        let window_rows = self.visible(
            vp.timeline_scroll_x
                .clamp(0., (self.total_width - vw).max(0.)),
            vw,
        );
        div()
            .w_full()
            .h(px(15.))
            .flex_shrink_0()
            .bg(colors::bg_canvas())
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, move |ev, window, cx| {
                let area = click_bounds.get();
                let w = f32::from(area.size.width);
                if w <= 0. || click_layout.rows.is_empty() {
                    return;
                }
                let ratio = (f32::from(ev.position.x - area.origin.x) / w).clamp(0., 1.);
                let row = ((ratio * click_layout.rows.len() as f32) as usize)
                    .min(click_layout.rows.len() - 1);
                let tab = services.engine.read(cx).active_tab();
                if LayoutKey::new(tab) != click_layout.key {
                    return;
                }
                if let Some(anchor) = click_layout.item(tab, row).map(|item| item.anchor) {
                    services.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
                }
            })
            .child(
                canvas(
                    move |area, _, _| bounds.set(area),
                    move |area, _, window, _| {
                        if layout.bins.is_empty() {
                            return;
                        }
                        let width = f32::from(area.size.width);
                        let dx = width / layout.bins.len() as f32;
                        let height = f32::from(area.size.height);
                        for (i, bin) in layout.bins.iter().enumerate() {
                            let h = (bin.peak as f32 / layout.max_bytes as f32).sqrt()
                                * (height - 3.).max(0.)
                                + 2.;
                            let color = if bin.issue {
                                colors::error_crimson()
                            } else if bin.key {
                                colors::keyframe_indigo()
                            } else {
                                colors::text_muted()
                            };
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(
                                        area.origin.x + px(i as f32 * dx),
                                        area.origin.y + px(height - h),
                                    ),
                                    size(px((dx - 0.5).max(0.5)), px(h)),
                                ),
                                color,
                            ));
                        }
                        let unit = width / layout.rows.len() as f32;
                        let w = (unit * window_rows.len() as f32).max(3.).min(width);
                        let x = (window_rows.start as f32 * unit).min(width - w);
                        window.paint_quad(fill(
                            Bounds::new(
                                point(area.origin.x + px(x), area.origin.y),
                                size(px(w), px(2.)),
                            ),
                            colors::accent_blue(),
                        ));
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
    use analyzer_core::{AnalysisSession, TrackKind, demo};

    #[test]
    fn overview_and_viewport_use_filtered_rows_and_invalidate_on_session_change() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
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
        assert!(original.bins.iter().any(|bin| bin.issue));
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
}
