use std::{cell::Cell, rc::Rc};

use analyzer_app::{
    AppCommand, ReferencePoint, ReferenceRegion, SessionId, SessionState, TimelineDimension,
    TimelineItem, TimelineItemCategory,
};
use analyzer_core::{EntityAnchor, FrameId, SourceId, SubUnitId};
use analyzer_decode::BlockRect;
use gpui::{Bounds, Pixels, Point, point, px, size};

pub const TIMELINE_ITEM_GAP: f32 = 4.0;
pub const TIMELINE_PAD_X: f32 = 4.0;
pub const TIMELINE_ZOOM_MIN: f32 = 0.25;
pub const TIMELINE_ZOOM_MAX: f32 = 2.5;

#[inline]
pub fn timeline_item_width(category: TimelineItemCategory) -> f32 {
    match category {
        TimelineItemCategory::Video => 116.0,
        TimelineItemCategory::Audio => 62.0,
        TimelineItemCategory::Config | TimelineItemCategory::Signaling => 74.0,
    }
}

/// Append one fixed-width card. The trailing pad is not a gap before the next card.
pub fn append_timeline_item(spans: &mut Vec<(f32, f32)>, category: TimelineItemCategory) -> f32 {
    let left = spans
        .last()
        .map_or(TIMELINE_PAD_X, |&(_, end)| end + TIMELINE_ITEM_GAP);
    let right = left + timeline_item_width(category);
    spans.push((left, right));
    right + TIMELINE_PAD_X
}

/// The left column follows the active slice. The right column follows the picture.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ReferenceViewport {
    pub source: SourceId,
    pub frame: FrameId,
    pub slice: Option<SubUnitId>,
    pub pages: [usize; 2],
    pub show_all_candidates: bool,
    pub show_order: bool,
}

impl ReferenceViewport {
    pub(crate) fn new(source: SourceId, frame: FrameId, slice: Option<SubUnitId>) -> Self {
        Self {
            source,
            frame,
            slice,
            pages: [0, 0],
            show_all_candidates: true,
            show_order: false,
        }
    }

    pub(crate) fn follow(mut self, frame: FrameId, slice: Option<SubUnitId>) -> Self {
        if self.frame != frame {
            return Self {
                show_all_candidates: self.show_all_candidates,
                show_order: self.show_order,
                ..Self::new(self.source, frame, slice)
            };
        }
        if self.slice != slice {
            self.slice = slice;
            self.pages[0] = 0;
        }
        self
    }
}

/// Retain stable identifiers, never an index into filtered layout rows.
/// A click navigates on release. A range never sends a navigation command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TimelineGesture {
    session: SessionId,
    dimension: TimelineDimension,
    anchor: EntityAnchor,
    origin: Option<FrameId>,
    end: Option<FrameId>,
}

impl TimelineGesture {
    pub(crate) fn start(tab: &SessionState, item: &TimelineItem, extend: bool) -> Self {
        Self {
            session: tab.id,
            dimension: tab.timeline_dimension,
            anchor: item.anchor,
            origin: if extend {
                tab.inspected_frame().or(item.frame_id)
            } else {
                item.frame_id
            },
            end: if extend { item.frame_id } else { None },
        }
    }

    fn matches(&self, tab: &SessionState) -> bool {
        self.session == tab.id && self.dimension == tab.timeline_dimension
    }

    pub(crate) fn moved(mut self, tab: &SessionState, item: &TimelineItem) -> Option<Self> {
        if !self.matches(tab) {
            return None;
        }
        if (self.anchor != item.anchor || self.end.is_some())
            && self.origin.is_some()
            && item.frame_id.is_some()
        {
            self.end = item.frame_id;
        }
        Some(self)
    }

    pub(crate) fn preview(&self, tab: &SessionState) -> Option<(usize, usize)> {
        if !self.matches(tab) {
            return None;
        }
        let a = tab.session.frame(self.origin?)?.index;
        let b = tab.session.frame(self.end?)?.index;
        Some((a.min(b), a.max(b)))
    }

    pub(crate) fn finish(self, tab: &SessionState, item: &TimelineItem) -> Option<AppCommand> {
        let state = self.moved(tab, item)?;
        if let Some(range) = state.preview(tab) {
            Some(AppCommand::SetFrameRange(range))
        } else {
            (self.anchor == item.anchor).then_some(AppCommand::SelectAnchor(item.anchor))
        }
    }
}

/// A measurement lane is independent of the output mixer and spectrogram.
/// Retain an ordinal only while the source, track and speaker order match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChannelReading {
    session: SessionId,
    source: SourceId,
    track: analyzer_core::TrackId,
    program: Option<analyzer_playback::AudioProgram>,
    layout: analyzer_playback::ChannelLayout,
    pub index: usize,
}

impl ChannelReading {
    pub(crate) fn at(
        tab: &SessionState,
        analysis: &analyzer_playback::AudioAnalysis,
        index: usize,
    ) -> Option<Self> {
        let analyzer_app::StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
            return None;
        };
        let track = tab.session.frame(frame_id)?.track_id;
        (index < analysis.channels.len() && analysis.channels.len() == analysis.layout.len()).then(
            || Self {
                session: tab.id,
                source: tab.session.source_id,
                track,
                program: tab.decode_program,
                layout: analysis.layout.clone(),
                index,
            },
        )
    }

    pub(crate) fn resolve(
        &self,
        tab: &SessionState,
        analysis: &analyzer_playback::AudioAnalysis,
    ) -> Option<usize> {
        (Self::at(tab, analysis, self.index).as_ref() == Some(self)).then_some(self.index)
    }
}

/// Ephemeral, high-frequency UI/viewport state local to the GPUI frontend.
///
/// Kept isolated from [`analyzer_app::WorkspaceEngine`] so 60Hz hover probing and horizontal
/// scroll only repaint the active stage/timeline panel and never leak UI ephemera into headless state.
pub struct ViewportStore {
    pub(crate) audio_reading: Option<ChannelReading>,
    pub(crate) preview_reading: Option<ChannelReading>,
    pub video: VideoViewport,
    /// Measure the entire stage, even when the paired pictures split its canvas.
    pub stage_size: Rc<Cell<gpui::Size<Pixels>>>,
    pub show_histogram: bool,
    pub last_consumed_scroll_seq: u64,
    pub last_consumed_timeline_scroll_seq: u64,
    /// Spans and total widths stay at 100% in the layout cache. Only scroll
    /// offsets, pointer positions and painted coordinates are in screen pixels.
    pub timeline_zoom: f32,
    pub timeline_scroll_x: f32,
    pub timeline_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Window coordinates survive a scroll or layout rebuild. A row index does not.
    pub timeline_pointer: Option<Point<Pixels>>,
    pub(crate) timeline_gesture: Option<TimelineGesture>,
}

impl Default for ViewportStore {
    fn default() -> Self {
        Self {
            video: VideoViewport::default(),
            audio_reading: None,
            preview_reading: None,
            stage_size: Rc::default(),
            show_histogram: false,
            last_consumed_scroll_seq: 0,
            last_consumed_timeline_scroll_seq: 0,
            timeline_zoom: 1.0,
            timeline_scroll_x: 0.0,
            timeline_bounds: Rc::new(Cell::new(Bounds::default())),
            timeline_pointer: None,
            timeline_gesture: None,
        }
    }
}

impl ViewportStore {
    pub fn adjust_zoom(&mut self, factor: f32) {
        self.video.zoom_by(factor, None);
    }

    fn max_timeline_scroll(&self, total_width: f32) -> f32 {
        let vw = f32::from(self.timeline_bounds.get().size.width);
        (total_width * self.timeline_zoom - vw).max(0.)
    }

    pub fn timeline_scroll(&self, total_width: f32) -> f32 {
        self.timeline_scroll_x
            .clamp(0., self.max_timeline_scroll(total_width))
    }

    pub fn scroll_timeline_by(&mut self, delta_px: f32, total_width: f32) {
        self.timeline_scroll_x = (self.timeline_scroll(total_width) + delta_px)
            .clamp(0., self.max_timeline_scroll(total_width));
    }

    /// Keep a point in the lane fixed under the pointer, except at the content edges.
    pub fn zoom_timeline_at(&mut self, zoom: f32, anchor_x: f32, total_width: f32) {
        let width = f32::from(self.timeline_bounds.get().size.width);
        if width <= 1. || total_width <= 0. || !zoom.is_finite() {
            return;
        }
        let anchor_x = anchor_x.clamp(0., width);
        let logical_x = (self.timeline_scroll(total_width) + anchor_x) / self.timeline_zoom;
        self.timeline_zoom = zoom.clamp(TIMELINE_ZOOM_MIN, TIMELINE_ZOOM_MAX);
        self.timeline_scroll_x = (logical_x * self.timeline_zoom - anchor_x)
            .clamp(0., self.max_timeline_scroll(total_width));
    }

    /// Toolbar zoom follows a visible selection. After a manual pan, zoom the
    /// part the user is exploring instead of jumping back to an offscreen item.
    pub fn zoom_timeline(&mut self, zoom: f32, selection: Option<(f32, f32)>, total_width: f32) {
        let width = f32::from(self.timeline_bounds.get().size.width);
        let anchor_x = selection
            .map(|(start, end)| {
                (start + end) * 0.5 * self.timeline_zoom - self.timeline_scroll(total_width)
            })
            .filter(|x| (0.0..=width).contains(x))
            .unwrap_or(width * 0.5);
        self.zoom_timeline_at(zoom, anchor_x, total_width);
    }

    pub fn center_timeline_item(&mut self, (start, end): (f32, f32), total_width: f32) {
        let width = f32::from(self.timeline_bounds.get().size.width);
        if width > 1. {
            self.timeline_scroll_x = ((start + end) * 0.5 * self.timeline_zoom - width * 0.5)
                .clamp(0., self.max_timeline_scroll(total_width));
        }
    }

    pub fn ensure_timeline_item_visible(&mut self, x0: f32, x1: f32, total_width: f32) {
        let vw = f32::from(self.timeline_bounds.get().size.width);
        if vw <= 1.0 {
            return;
        }
        let (left, right) = (x0 * self.timeline_zoom, x1 * self.timeline_zoom);
        let min_scroll = right + 24. - vw;
        let max_scroll = left - 24.;
        if min_scroll >= max_scroll {
            self.center_timeline_item((x0, x1), total_width);
        } else {
            self.timeline_scroll_x = self
                .timeline_scroll(total_width)
                .clamp(min_scroll, max_scroll)
                .clamp(0., self.max_timeline_scroll(total_width));
        }
    }

    pub fn hovered_timeline_item(&self, spans: &[(f32, f32)], total_width: f32) -> Option<usize> {
        self.hit_test_timeline_items(spans, total_width, self.timeline_pointer?)
    }

    /// Hit-test a window pointer coordinate against fixed-width scrollable timeline items.
    pub fn hit_test_timeline_items(
        &self,
        spans: &[(f32, f32)],
        total_width: f32,
        pos: Point<Pixels>,
    ) -> Option<usize> {
        if spans.is_empty() {
            return None;
        }
        let bounds = self.timeline_bounds.get();
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        if vw <= 1.0 || vh <= 1.0 {
            return None;
        }
        let ox: f32 = bounds.origin.x.into();
        let oy: f32 = bounds.origin.y.into();
        let mx: f32 = pos.x.into();
        let my: f32 = pos.y.into();
        if mx < ox || mx > ox + vw || my < oy || my > oy + vh {
            return None;
        }

        let content_x = (mx - ox + self.timeline_scroll(total_width)) / self.timeline_zoom;

        let index = spans.partition_point(|&(_, right)| right + 2. < content_x);
        spans
            .get(index)
            .and_then(|&(left, _)| (left - 2. <= content_x).then_some(index))
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum BlockOverlay {
    #[default]
    Off,
    Grid,
    Motion,
    Qp,
    References,
    Prediction,
}

/// Zoom is expressed in device pixels per source pixel. None continuously fits
/// the image, including after docking or moving a window between displays.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct VideoViewport {
    pub reference_graph: Option<ReferenceViewport>,
    viewport: Bounds<Pixels>,
    dims: (u32, u32),
    device_scale: f32,
    pub zoom: Option<f32>,
    pub(crate) blocks: BlockOverlay,
    pub(crate) region_component: analyzer_playback::reconstruction::Component,
    pub(crate) region_depth: u8,
    pub(crate) region_coefficient: usize,
    pub(crate) region_zoom: bool,
    pub(crate) expand_inputs: bool,
    pub(crate) region_input_page: usize,
    pan: Point<Pixels>,
    pointer: Option<Point<Pixels>>,
    pub locked: Option<(u32, u32)>,
    drag: Option<VideoDrag>,
}

#[derive(Clone, Copy, PartialEq)]
struct VideoDrag {
    start: Point<Pixels>,
    pan: Point<Pixels>,
    moved: bool,
}

impl VideoViewport {
    /// Keep scale and pan for the same track, never a pointer or pending drag
    /// belonging to another surface.
    pub(crate) fn parked(self) -> Self {
        Self {
            pointer: None,
            drag: None,
            locked: None,
            ..self
        }
    }

    pub fn layout(&mut self, viewport: Bounds<Pixels>, dims: (u32, u32), device_scale: f32) {
        if (self.viewport, self.dims, self.device_scale) == (viewport, dims, device_scale) {
            return;
        }
        if self.dims != dims {
            self.zoom = None;
            self.pointer = None;
            self.locked = None;
            self.pan = Point::default();
        }
        self.viewport = viewport;
        self.dims = dims;
        self.device_scale = device_scale;
        self.drag = None;
        self.clamp_pan();
        // Entering a split view can put a previously visible probe off screen.
        if let Some(zoom) = self.zoom
            && let Some(center) = self.locked.and_then(|p| self.geometry()?.pixel_center(p))
            && !viewport.contains(&center)
        {
            self.zoom_to(zoom, None);
        }
    }

    fn fit_scale(&self) -> Option<f32> {
        let (w, h) = self.dims;
        if w == 0 || h == 0 || self.viewport.is_empty() || self.device_scale <= 0. {
            return None;
        }
        Some(
            (f32::from(self.viewport.size.width) / w as f32)
                .min(f32::from(self.viewport.size.height) / h as f32),
        )
    }

    /// The single transform used by image paint, hit testing and the probe ring.
    pub fn geometry(&self) -> Option<VideoGeometry> {
        let fit = self.fit_scale()?;
        let scale = self.zoom.map_or(fit, |z| z / self.device_scale);
        let (w, h) = self.dims;
        let mut bounds = Bounds::centered_at(
            self.viewport.center() + self.pan,
            size(px(w as f32 * scale), px(h as f32 * scale)),
        );
        // Match the GPU's device-pixel alignment at native resolution.
        if self.zoom == Some(1.) {
            let snap =
                |p: Pixels| px((f32::from(p) * self.device_scale).round() / self.device_scale);
            bounds.origin = point(snap(bounds.origin.x), snap(bounds.origin.y));
        }
        Some(VideoGeometry {
            bounds,
            scale,
            dims: self.dims,
        })
    }

    pub fn visible_pixels(&self) -> Option<BlockRect> {
        self.geometry()?.visible_pixels(self.viewport)
    }

    /// Fit each pane independently. With explicit magnification, follow the
    /// selected sample without changing the main viewport or rounding motion.
    pub(crate) fn reference_geometry(
        &self,
        viewport: Bounds<Pixels>,
        dims: (u32, u32),
        device_scale: f32,
        projection: Option<ReferencePoint>,
    ) -> Option<VideoGeometry> {
        let mut other = Self {
            viewport,
            dims,
            device_scale,
            zoom: self.zoom,
            pan: self.pan,
            ..Self::default()
        };
        if self.zoom.is_some()
            && let Some(center) = projection.and_then(|p| other.geometry()?.reference_center(p))
        {
            other.pan += viewport.center() - center;
        }
        other.clamp_pan();
        other.geometry()
    }

    fn clamp_pan(&mut self) {
        if let Some(image) = self.geometry() {
            let limit = |excess: Pixels| (excess / 2.).max(px(0.));
            let dx = limit(image.bounds.size.width - self.viewport.size.width);
            let dy = limit(image.bounds.size.height - self.viewport.size.height);
            self.pan = point(self.pan.x.clamp(-dx, dx), self.pan.y.clamp(-dy, dy));
        }
    }

    pub fn fit(&mut self) {
        self.zoom = None;
        self.pan = Point::default();
        self.drag = None;
    }

    pub fn actual_size(&mut self) {
        self.zoom_to(1., None);
    }

    pub fn zoom_by(&mut self, factor: f32, pointer: Option<Point<Pixels>>) {
        let Some(fit) = self.fit_scale().map(|s| s * self.device_scale) else {
            return;
        };
        if !factor.is_finite() || factor <= 0. {
            return;
        }
        // Both Fit and 1:1 must be reachable, even for a tiny preview of a 4K stream.
        let zoom = (self.zoom.unwrap_or(fit) * factor).clamp(fit.min(1.), fit.max(1.) * 8.);
        if (zoom - fit).abs() < f32::EPSILON {
            self.fit();
        } else {
            self.zoom_to(zoom, pointer);
        }
    }

    fn zoom_to(&mut self, zoom: f32, pointer: Option<Point<Pixels>>) {
        let Some(image) = self.geometry() else { return };
        let center = self.viewport.center();
        let anchor = pointer.filter(|p| image.bounds.contains(p));
        let source = anchor
            .or_else(|| self.locked.and_then(|p| image.pixel_center(p)))
            .unwrap_or(center);
        let ratio = zoom / self.device_scale / image.scale;
        self.pan = anchor.unwrap_or(center) - center - (source - image.bounds.center()) * ratio;
        self.zoom = Some(zoom);
        self.drag = None;
        self.clamp_pan();
    }

    fn pixel_at(&self, position: Point<Pixels>) -> Option<(u32, u32)> {
        let image = self.geometry()?;
        if !self.viewport.contains(&position) || !image.bounds.contains(&position) {
            return None;
        }
        let local = position - image.bounds.origin;
        let index = |p: Pixels, max: u32| ((f32::from(p) / image.scale) as u32).min(max - 1);
        Some((index(local.x, self.dims.0), index(local.y, self.dims.1)))
    }

    pub fn probe(&self) -> Option<(u32, u32)> {
        self.locked
            .or_else(|| self.pointer.and_then(|p| self.pixel_at(p)))
    }

    /// Keep subpixel pointer motion for subsequent zoom/resize, but only
    /// invalidate the stage when the visible probe or interaction changes.
    pub fn needs_repaint(&self, before: Self) -> bool {
        self.probe() != before.probe()
            || *self
                != Self {
                    pointer: self.pointer,
                    ..before
                }
    }

    pub fn can_pan(&self) -> bool {
        self.zoom.is_some()
            && self.geometry().is_some_and(|image| {
                image.bounds.size.width > self.viewport.size.width
                    || image.bounds.size.height > self.viewport.size.height
            })
    }

    pub fn panning(&self) -> bool {
        self.drag.is_some_and(|d| d.moved) && self.can_pan()
    }

    /// Leave a scroll at the edge to the enclosing panel. A gesture must
    /// never unlock the probe or turn an in-progress drag into a click.
    pub fn scroll_by(&mut self, delta: Point<Pixels>) -> bool {
        if !self.can_pan() || self.drag.is_some() {
            return false;
        }
        let before = self.pan;
        self.pan += delta;
        self.clamp_pan();
        self.pan != before
    }

    pub fn press(&mut self, pos: Point<Pixels>) {
        self.drag = self.pixel_at(pos).map(|_| VideoDrag {
            start: pos,
            pan: self.pan,
            moved: false,
        });
    }

    /// A hover transition can arrive between mouse-down and mouse-up. Only
    /// release (including outside the viewport) should finish that gesture.
    pub fn hover(&mut self, pos: Option<Point<Pixels>>) {
        self.pointer = pos;
    }

    pub fn drag_to(&mut self, pos: Point<Pixels>) {
        self.pointer = Some(pos);
        if let Some(drag) = &mut self.drag {
            let delta = pos - drag.start;
            drag.moved |= delta.x.abs().max(delta.y.abs()) >= px(3.);
            if drag.moved {
                self.pan = drag.pan + delta;
                self.clamp_pan();
            }
        }
    }

    pub fn release(&mut self, pos: Option<Point<Pixels>>) {
        self.release_probe(pos, false);
    }

    pub(crate) fn release_probe(&mut self, pos: Option<Point<Pixels>>, paired: bool) {
        if let Some(pos) = pos {
            self.drag_to(pos);
        } else {
            self.pointer = None;
        }
        if let Some(drag) = self.drag.take()
            && !drag.moved
            && let Some(pixel) = pos.and_then(|p| self.pixel_at(p))
        {
            self.locked =
                (self.locked.is_none() || paired && self.locked != Some(pixel)).then_some(pixel);
        }
    }
}

pub(crate) struct VideoGeometry {
    pub bounds: Bounds<Pixels>,
    pub scale: f32,
    dims: (u32, u32),
}

impl VideoGeometry {
    /// Center the visible coding unit in the prediction detail without
    /// moving the primary picture or changing its zoom.
    pub(crate) fn fit_block(
        viewport: Bounds<Pixels>,
        dims: (u32, u32),
        block: BlockRect,
    ) -> Option<Self> {
        if viewport.is_empty()
            || dims.0 == 0
            || dims.1 == 0
            || block.width == 0
            || block.height == 0
        {
            return None;
        }
        let scale = (f32::from(viewport.size.width) / block.width as f32)
            .min(f32::from(viewport.size.height) / block.height as f32)
            * 0.8;
        let edge = |n| px(n as f32 * scale);
        let offset = point(
            edge(block.x) + edge(block.width) / 2.,
            edge(block.y) + edge(block.height) / 2.,
        );
        Some(Self {
            bounds: Bounds::new(viewport.center() - offset, size(edge(dims.0), edge(dims.1))),
            scale,
            dims,
        })
    }

    /// Block edges and pixel centers share the same snapped image origin.
    pub fn block_bounds(&self, rect: BlockRect) -> Bounds<Pixels> {
        let edge = |n| px(n as f32 * self.scale);
        Bounds::new(
            self.bounds.origin + point(edge(rect.x), edge(rect.y)),
            size(edge(rect.width), edge(rect.height)),
        )
    }

    /// Include the fractional pixel at either edge of a magnified viewport.
    pub fn visible_pixels(&self, viewport: Bounds<Pixels>) -> Option<BlockRect> {
        let visible = self.bounds.intersect(&viewport);
        if visible.is_empty() {
            return None;
        }
        let start = visible.origin - self.bounds.origin;
        let end = visible.bottom_right() - self.bounds.origin;
        let low = |n: Pixels| (f32::from(n) / self.scale).floor() as u32;
        let high = |n: Pixels| (f32::from(n) / self.scale).ceil() as u32;
        let (x, y) = (low(start.x), low(start.y));
        Some(BlockRect {
            x,
            y,
            width: high(end.x).min(self.dims.0).saturating_sub(x),
            height: high(end.y).min(self.dims.1).saturating_sub(y),
        })
    }

    pub fn pixel_center(&self, (x, y): (u32, u32)) -> Option<Point<Pixels>> {
        if x >= self.dims.0 || y >= self.dims.1 {
            return None;
        }
        let offset = |n| px((n as f32 + 0.5) * self.scale);
        Some(self.bounds.origin + point(offset(x), offset(y)))
    }

    pub(crate) fn reference_center(&self, p: ReferencePoint) -> Option<Point<Pixels>> {
        (p.region == ReferenceRegion::Visible).then(|| {
            let offset = |q: i64| px((q as f32 / 4. + 0.5) * self.scale);
            self.bounds.origin + point(offset(p.x_quarters), offset(p.y_quarters))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_reading_follows_one_track_and_speaker_order() {
        use analyzer_playback::{ChannelLayout, DecodedAudioChunk};
        let bytes = include_bytes!("../../../decode/tests/audio.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("audio.mp4", bytes.as_slice().into(), None)
                .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "audio".into(), None, false, session);
        let mut audio = DecodedAudioChunk {
            layout: ChannelLayout::stereo(),
            sample_rate: 48_000,
            samples: vec![0.; 1024],
            probe: None,
            gaps: Vec::new(),
        }
        .analysis();
        tab.select_anchor(EntityAnchor::Frame(FrameId(5)), true);
        let reading = ChannelReading::at(&tab, &audio, 1).unwrap();
        assert!(ChannelReading::at(&tab, &audio, 2).is_none());
        let track = tab.session.frame(FrameId(5)).unwrap().track_id;
        let next = tab
            .session
            .frames
            .iter()
            .find(|f| {
                f.track_id == track
                    && f.id > FrameId(5)
                    && f.kind == analyzer_core::FrameKind::Audio
            })
            .unwrap()
            .id;
        tab.select_anchor(EntityAnchor::Frame(next), true);
        assert_eq!(reading.resolve(&tab, &audio), Some(1));
        tab.decode_program = Some(analyzer_playback::AudioProgram::Independent(1));
        assert_eq!(reading.resolve(&tab, &audio), None);
        tab.decode_program = None;
        audio.layout = ChannelLayout::discrete(2);
        assert_eq!(reading.resolve(&tab, &audio), None);
        audio.layout = ChannelLayout::stereo();
        tab.select_anchor(EntityAnchor::Frame(FrameId(6)), true);
        assert_eq!(reading.resolve(&tab, &audio), None);
        tab.select_anchor(EntityAnchor::Frame(FrameId(5)), true);
        tab.id = SessionId(2);
        assert_eq!(reading.resolve(&tab, &audio), None);
    }

    fn preview(dims: (u32, u32), dpr: f32) -> VideoViewport {
        let mut view = VideoViewport::default();
        view.layout(
            Bounds::new(point(px(100.), px(50.)), size(px(640.), px(480.))),
            dims,
            dpr,
        );
        view
    }

    #[test]
    fn slice_steps_preserve_reverse_links_and_picture_steps_forget_both_pages() {
        use analyzer_core::ByteSource;
        let bytes = include_bytes!("../../../decode/tests/translation.h265");
        let session = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("translation.h265", bytes.as_slice().into()),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let first = Some(SubUnitId(3));
        let mut view = ReferenceViewport::new(session.source_id, FrameId(3), first);
        assert!(view.show_all_candidates && !view.show_order);
        view.pages = [1, 2];
        view.show_all_candidates = false;
        view.show_order = true;
        assert!(view.follow(FrameId(3), first) == view);
        for slice in [Some(SubUnitId(4)), None, first] {
            view = view.follow(FrameId(3), slice);
            assert_eq!(view.pages, [0, 2]);
            assert!(!view.show_all_candidates && view.show_order);
        }
        view.pages[0] = 1;
        view = view.follow(FrameId(4), None).follow(FrameId(3), first);
        assert_eq!(view.pages, [0, 0]);
        assert!(!view.show_all_candidates && view.show_order);
    }

    #[test]
    fn prediction_detail_centers_the_visible_unit_and_keeps_an_edge_sample_in_view() {
        let viewport = Bounds::new(point(px(20.), px(80.)), size(px(144.), px(100.)));
        let parent = BlockRect {
            x: 48,
            y: 32,
            width: 14,
            height: 14,
        };
        let fit = VideoGeometry::fit_block;
        assert!(fit(Bounds::default(), (62, 46), parent).is_none());
        for dims in [(0, 46), (62, 0)] {
            assert!(fit(viewport, dims, parent).is_none());
        }
        for block in [
            BlockRect { width: 0, ..parent },
            BlockRect {
                height: 0,
                ..parent
            },
        ] {
            assert!(fit(viewport, (62, 46), block).is_none());
        }
        let geometry = fit(viewport, (62, 46), parent).unwrap();
        let coding = geometry.block_bounds(parent);
        assert!((f32::from(coding.center().x - viewport.center().x)).abs() < 0.001);
        assert!((f32::from(coding.center().y - viewport.center().y)).abs() < 0.001);
        let sample = geometry.pixel_center((61, 45)).unwrap();
        assert!(viewport.contains(&sample));
        let partition = geometry.block_bounds(BlockRect {
            x: 56,
            y: 40,
            width: 6,
            height: 6,
        });
        assert!(partition.contains(&sample));
        assert!(!partition.contains(&geometry.pixel_center((55, 40)).unwrap()));
    }

    #[test]
    fn parking_a_source_keeps_the_transform_but_cancels_the_pointer_gesture() {
        let mut view = preview((1920, 1080), 2.);
        view.actual_size();
        let center = view.viewport.center();
        view.press(center);
        view.drag_to(center + point(px(20.), px(14.)));
        assert!(view.panning());
        view.locked = Some((96, 64));
        let mut parked = view.parked();
        assert_eq!(parked.zoom, view.zoom);
        assert_eq!(parked.pan, view.pan);
        assert!(!parked.panning());
        assert!(parked.probe().is_none());
        // A release delivered to the restored surface must not lock a pixel.
        parked.release(Some(center));
        assert!(parked.locked.is_none());
    }

    #[test]
    fn motion_within_one_pixel_is_quiet_and_resolution_changes_reset_the_probe() {
        let mut view = preview((320, 180), 1.);
        view.zoom_by(2., None);
        view.hover(Some(point(px(420.1), px(290.1))));
        let initial = view;
        view.hover(Some(point(px(420.2), px(290.2))));
        assert!(!view.needs_repaint(initial));
        view.hover(Some(point(px(430.), px(290.))));
        assert!(view.needs_repaint(initial));
        view.locked = view.probe();
        view.layout(view.viewport, (120, 80), 1.);
        assert_eq!(view.probe(), None);
        assert!(view.zoom.is_none());
    }

    #[test]
    fn probe_tracks_the_painted_pixel_across_resizes_and_zoom() {
        let mut view = preview((320, 192), 1.);
        let sample = (96, 64);
        for (width, zoom) in [(860., 1.), (1100., 1.), (480., 2.)] {
            let bounds = Bounds::new(point(px(50.), px(100.)), size(px(width), px(360.)));
            view.layout(bounds, (320, 192), 1.);
            view.zoom_by(zoom, None);
            let image = view.geometry().unwrap();
            let pos = image.pixel_center(sample).unwrap();
            assert_eq!(view.pixel_at(pos), Some(sample));
            assert!(image.pixel_center((320, 0)).is_none());
            if zoom == 1. {
                assert_eq!(view.pixel_at(point(px(51.), px(280.))), None);
            }
        }
    }

    #[test]
    fn viewport_maps_window_pos_to_pixel_coordinates() {
        let mut view = preview((320, 180), 1.);
        assert_eq!(view.probe(), None);
        assert_eq!(view.pixel_at(point(px(420.), px(290.))), Some((160, 90)));
        assert_eq!(view.pixel_at(point(px(10.), px(290.))), None);
        view.press(point(px(420.), px(51.)));
        view.release(Some(point(px(420.), px(51.))));
        assert!(view.locked.is_none());
        view.hover(Some(point(px(420.), px(290.))));
        assert_eq!(view.probe(), Some((160, 90)));
        view.hover(None);
        assert_eq!(view.probe(), None);
    }

    #[test]
    fn cropped_block_edges_follow_fit_device_scale_and_pan() {
        let mut view = preview((94, 62), 2.);
        let corner = BlockRect {
            x: 64,
            y: 32,
            width: 30,
            height: 30,
        };
        let image = view.geometry().unwrap();
        let visible = image.visible_pixels(view.viewport).unwrap();
        assert_eq!(
            (visible.x, visible.y, visible.width, visible.height),
            (0, 0, 94, 62)
        );
        let bounds = image.block_bounds(corner);
        assert!(bounds.contains(&image.pixel_center((93, 61)).unwrap()));
        assert!(!bounds.contains(&image.pixel_center((64, 31)).unwrap()));
        assert!(bounds.contains(&image.pixel_center((64, 32)).unwrap()));

        view.actual_size();
        let image = view.geometry().unwrap();
        assert_eq!(image.block_bounds(corner).size, size(px(15.), px(15.)));
        let center = view.viewport.center();
        view.layout(
            Bounds::centered_at(center, size(px(20.), px(15.))),
            (94, 62),
            2.,
        );
        view.press(center);
        view.release(Some(center - point(px(50.), px(50.))));
        let image = view.geometry().unwrap();
        let visible = image.visible_pixels(view.viewport).unwrap();
        assert_eq!(
            (visible.x, visible.y, visible.width, visible.height),
            (54, 32, 40, 30)
        );
        assert_eq!(
            image.block_bounds(corner).bottom_right(),
            view.viewport.bottom_right()
        );
    }

    #[test]
    fn paired_click_moves_the_probe_and_drag_keeps_the_previous_lock() {
        let mut view = preview((640, 480), 1.);
        let center = view.viewport.center();
        let next = center + point(px(8.), px(6.));
        view.press(center);
        view.release_probe(Some(center), true);
        assert_eq!(view.locked, Some((320, 240)));
        view.press(next);
        view.release_probe(Some(next), true);
        assert_eq!(view.locked, Some((328, 246)));
        view.press(next);
        view.release_probe(Some(center), true);
        assert_eq!(view.locked, Some((328, 246)));
        view.press(next);
        view.release_probe(Some(next), true);
        assert_eq!(view.locked, None);
    }

    #[test]
    fn paired_view_keeps_zoom_and_tracks_only_visible_quarter_samples() {
        let mut view = preview((640, 480), 2.);
        view.locked = Some((570, 240));
        view.zoom_by(2., None);
        let pane = Bounds::new(point(px(0.), px(0.)), size(px(240.), px(220.)));
        view.layout(pane, (640, 480), 2.);
        assert!(pane.contains(&view.geometry().unwrap().pixel_center((570, 240)).unwrap()));
        let before = view;
        let p = ReferencePoint {
            rows: Default::default(),
            x_quarters: 401,
            y_quarters: 402,
            region: ReferenceRegion::Visible,
        };
        let image = view
            .reference_geometry(pane, (512, 512), 2., Some(p))
            .unwrap();
        assert_eq!(image.scale, view.geometry().unwrap().scale);
        assert_eq!(image.reference_center(p), Some(pane.center()));
        let pixel = image.pixel_center((100, 100)).unwrap();
        assert_eq!(pane.center() - pixel, point(px(0.5), px(1.)));
        for region in [ReferenceRegion::Cropped, ReferenceRegion::Extended] {
            assert!(
                image
                    .reference_center(ReferencePoint { region, ..p })
                    .is_none()
            );
        }
        assert!(view == before);
        view.fit();
        let image = view.reference_geometry(pane, (100, 200), 2., None).unwrap();
        assert_eq!(image.bounds.size, size(px(110.), px(220.)));
    }

    #[test]
    fn native_scale_is_one_device_pixel_and_survives_resize() {
        let mut view = preview((320, 180), 2.);
        view.actual_size();
        let image = view.geometry().unwrap();
        assert_eq!(image.bounds.size, size(px(160.), px(90.)));
        assert_eq!(
            view.pixel_at(image.pixel_center((319, 179)).unwrap()),
            Some((319, 179))
        );
        let bounds = Bounds::new(point(px(34.), px(42.)), size(px(81.), px(71.)));
        view.layout(bounds, (320, 180), 1.);
        assert_eq!(
            view.geometry().unwrap().bounds.size,
            size(px(320.), px(180.))
        );
        view.fit();
        assert_eq!(
            view.geometry().unwrap().bounds.size.width,
            bounds.size.width
        );
    }

    #[test]
    fn deferred_hover_cannot_cancel_a_click_or_pan() {
        let mut view = preview((640, 480), 1.);
        let pos = view.viewport.center();
        view.press(pos);
        view.hover(Some(pos));
        view.release(Some(pos));
        assert_eq!(view.locked, Some((320, 240)));

        view.zoom_by(2., None);
        view.press(pos);
        view.hover(None);
        view.drag_to(pos + point(px(30.), px(10.)));
        assert!(view.panning());
        view.release(None);
        assert_eq!(view.locked, Some((320, 240)));
        assert!(!view.panning());
    }

    #[test]
    fn scrolling_pans_both_axes_without_zooming_or_releasing_the_pixel() {
        let mut view = preview((640, 480), 1.);
        let delta = point(px(30.), px(-20.));
        assert!(!view.scroll_by(delta));
        let center = view.viewport.center();
        view.press(center);
        view.release(Some(center));
        view.zoom_by(2., None);
        let zoom = view.zoom;
        let bounds = view.geometry().unwrap().bounds;
        assert!(view.scroll_by(delta));
        assert_eq!(
            view.geometry().unwrap().bounds.origin,
            bounds.origin + delta
        );
        assert_eq!(view.zoom, zoom);
        assert_eq!(view.locked, Some((320, 240)));
        let end = point(px(5000.), px(-5000.));
        assert!(view.scroll_by(end));
        assert!(!view.scroll_by(end));
        assert_eq!(
            view.geometry().unwrap().bounds.origin.x,
            view.viewport.origin.x
        );
        assert_eq!(
            view.geometry().unwrap().bounds.bottom(),
            view.viewport.bottom()
        );
    }

    #[test]
    fn pointer_zoom_and_bounded_pan_do_not_toggle_a_locked_probe() {
        let mut view = preview((640, 480), 1.);
        let anchor = point(px(540.5), px(240.5));
        view.press(anchor);
        view.release(Some(anchor));
        let sample = (440, 190);
        assert_eq!(view.locked, Some(sample));
        view.zoom_by(2., Some(anchor));
        assert_eq!(view.pixel_at(anchor), Some(sample));
        let end = point(px(101.), px(51.));
        view.press(anchor);
        view.drag_to(end);
        view.release(Some(end));
        let image = view.geometry().unwrap();
        assert_eq!(image.bounds.right(), view.viewport.right());
        assert!(image.bounds.bottom() >= view.viewport.bottom());
        assert_eq!(view.probe(), Some(sample));
        assert_eq!(view.locked, Some(sample));
        assert!(view.can_pan());
        view.zoom_by(1., None);
        assert_eq!(view.pixel_at(view.viewport.center()), Some(sample));
        view.fit();
        assert!(!view.can_pan());
        assert_eq!(view.geometry().unwrap().bounds, view.viewport);
        view.press(anchor);
        view.release(None);
        assert!(!view.panning());
        assert_eq!(view.locked, Some(sample));
        view.press(anchor);
        view.release(Some(anchor));
        assert!(view.locked.is_none());
    }

    #[test]
    fn drag_and_resolution_changes_cannot_create_stale_locks() {
        let mut view = preview((3840, 2160), 2.);
        let pos = view.viewport.center();
        view.actual_size();
        view.press(pos);
        view.drag_to(pos + point(px(20.), px(12.)));
        assert!(view.panning());
        view.release(Some(pos));
        assert_eq!(view.locked, None);
        view.press(pos);
        view.release(Some(pos));
        assert!(view.locked.is_some());
        view.layout(view.viewport, (1920, 1080), 2.);
        assert_eq!(view.locked, None);
        assert_eq!(view.pixel_at(pos), Some((960, 540)));
    }

    #[test]
    fn timeline_zoom_keeps_pointer_and_selection_anchors_until_an_edge() {
        let mut vp = ViewportStore::default();
        vp.timeline_bounds.set(Bounds::new(
            point(px(40.), px(20.)),
            size(px(400.), px(80.)),
        ));
        let mut spans = Vec::new();
        let mut total = 0.;
        for _ in 0..40 {
            total = append_timeline_item(&mut spans, TimelineItemCategory::Video);
        }
        vp.scroll_timeline_by(1150., total);
        vp.timeline_pointer = Some(point(px(285.), px(45.)));
        let pointer_x = 245.;
        let under_pointer = vp.hovered_timeline_item(&spans, total);
        assert_eq!(under_pointer, Some(11));
        for zoom in [2.5, 0.5, 0.25, 1.] {
            vp.zoom_timeline_at(zoom, pointer_x, total);
            assert_eq!(vp.hovered_timeline_item(&spans, total), under_pointer);
            assert_eq!((vp.timeline_scroll(total) + pointer_x) / zoom, 1395.);
        }

        // A visible selection stays at its previous x, including on reset.
        vp.zoom_timeline(2., Some(spans[10]), total);
        assert_eq!(1262. * vp.timeline_zoom - vp.timeline_scroll(total), 112.);
        vp.zoom_timeline(1., Some(spans[10]), total);
        assert_eq!(vp.timeline_scroll(total), 1150.);
        // An offscreen selection leaves the viewport center fixed.
        vp.zoom_timeline(1.5, Some(spans[39]), total);
        assert_eq!((vp.timeline_scroll(total) + 200.) / vp.timeline_zoom, 1350.);
        vp.center_timeline_item(spans[39], total);
        assert_eq!(vp.timeline_scroll(total), total * 1.5 - 400.);
        vp.center_timeline_item(spans[0], total);
        assert_eq!(vp.timeline_scroll(total), 0.);
    }

    #[test]
    fn timeline_reveal_clamps_zoom_and_centers_oversized_cards() {
        let mut vp = ViewportStore::default();
        vp.timeline_bounds
            .set(Bounds::new(point(px(0.), px(0.)), size(px(200.), px(64.))));
        vp.zoom_timeline_at(20., 0., 1200.);
        assert_eq!(vp.timeline_zoom, TIMELINE_ZOOM_MAX);
        vp.ensure_timeline_item_visible(300., 416., 1200.);
        assert_eq!(vp.timeline_scroll(1200.), 358. * TIMELINE_ZOOM_MAX - 100.);
        vp.zoom_timeline_at(0., 100., 1200.);
        assert_eq!(vp.timeline_zoom, TIMELINE_ZOOM_MIN);
        vp.ensure_timeline_item_visible(1080., 1196., 1200.);
        assert_eq!(vp.timeline_scroll(1200.), 100.);
        vp.ensure_timeline_item_visible(4., 120., 1200.);
        assert_eq!(vp.timeline_scroll(1200.), 0.);
    }

    #[test]
    fn timeline_drag_is_local_until_release_and_bound_to_its_source() {
        use analyzer_inputs::demo;
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Frame(FrameId(3)), true);
        let start = tab.timeline_model.frame_items[9].clone();
        let end = tab.timeline_model.frame_items[5].clone();
        let press = TimelineGesture::start(&tab, &start, false);
        assert_eq!(press.preview(&tab), None);
        assert_eq!(
            press.finish(&tab, &start),
            Some(AppCommand::SelectAnchor(start.anchor))
        );
        let drag = press.moved(&tab, &end).unwrap();
        assert_eq!(drag.preview(&tab), Some((5, 9)));
        assert_eq!(
            drag.finish(&tab, &end),
            Some(AppCommand::SetFrameRange((5, 9)))
        );
        assert_eq!(
            TimelineGesture::start(&tab, &start, true).finish(&tab, &start),
            Some(AppCommand::SetFrameRange((3, 9)))
        );
        assert_eq!(tab.frame_range(), None);
        assert_eq!(tab.inspected_frame(), Some(FrameId(3)));
        tab.id = SessionId(2);
        assert_eq!(drag.finish(&tab, &end), None);
    }

    #[test]
    fn timeline_fixed_width_layout_scroll_and_hit_testing() {
        let categories = [
            TimelineItemCategory::Config,
            TimelineItemCategory::Video,
            TimelineItemCategory::Audio,
            TimelineItemCategory::Video,
        ];
        let mut spans = Vec::new();
        let mut total_w = 0.;
        for category in categories {
            total_w = append_timeline_item(&mut spans, category);
        }
        // Config (74) + Video (116) + Audio (62) + Video (116) + 3*4 gaps + 2*4 pads = 388px
        assert_eq!(spans.len(), 4);
        assert!((spans[0].1 - spans[0].0 - 74.0).abs() < 1e-4);
        assert!((spans[1].1 - spans[1].0 - 116.0).abs() < 1e-4);
        assert!((spans[2].1 - spans[2].0 - 62.0).abs() < 1e-4);
        assert!((total_w - 388.0).abs() < 1e-4);

        let mut vp = ViewportStore::default();
        vp.timeline_bounds.set(Bounds {
            origin: point(px(20.0), px(10.0)),
            size: size(px(200.0), px(90.0)),
        });

        // Window x = 20 + 95 -> rel_x = 95 -> inside Video #1 (spans[1] = 82..198)
        assert_eq!(
            vp.hit_test_timeline_items(&spans, total_w, point(px(115.0), px(40.0))),
            Some(1)
        );

        vp.timeline_pointer = Some(point(px(115.), px(40.)));
        assert_eq!(vp.hovered_timeline_item(&spans, total_w), Some(1));

        // Scroll right by 180px (clamped to total_w - 200 = 188) -> rel_x = 95 maps to content_x = 275 -> Video #3 (268..384)
        vp.scroll_timeline_by(180.0, total_w);
        assert!((vp.timeline_scroll_x - 180.0).abs() < 1e-4);
        assert_eq!(vp.hovered_timeline_item(&spans, total_w), Some(3));

        // The same pointer after a filter or session change must follow the new geometry.
        let mut filtered = Vec::new();
        let filtered_w = append_timeline_item(&mut filtered, TimelineItemCategory::Video);
        assert_eq!(vp.hovered_timeline_item(&filtered, filtered_w), Some(0));
        assert_eq!(vp.hovered_timeline_item(&[], 0.), None);
        vp.timeline_pointer = None;
        assert_eq!(vp.hovered_timeline_item(&spans, total_w), None);
    }
}
