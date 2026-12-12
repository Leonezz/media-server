use std::{cell::Cell, rc::Rc};

use analyzer_app::TimelineItemCategory;
use gpui::{Bounds, Pixels, Point};

pub const TIMELINE_ITEM_GAP: f32 = 4.0;
pub const TIMELINE_PAD_X: f32 = 4.0;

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

/// Ephemeral, high-frequency UI/viewport state local to the GPUI frontend.
///
/// Kept isolated from [`analyzer_app::WorkspaceEngine`] so 60Hz hover probing and horizontal
/// scroll only repaint the active stage/timeline panel and never leak UI ephemera into headless state.
pub struct ViewportStore {
    pub probe_coord: (u32, u32),
    pub probe_locked: bool,
    pub canvas_zoom: f32,
    pub viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub show_histogram: bool,
    pub last_consumed_scroll_seq: u64,
    pub last_consumed_timeline_scroll_seq: u64,
    pub timeline_scroll_x: f32,
    pub timeline_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub timeline_hover_idx: Option<usize>,
    pub timeline_drag_start_frame: Option<usize>,
}

impl Default for ViewportStore {
    fn default() -> Self {
        Self {
            probe_coord: (96, 64),
            probe_locked: false,
            canvas_zoom: 1.0,
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
            show_histogram: false,
            last_consumed_scroll_seq: 0,
            last_consumed_timeline_scroll_seq: 0,
            timeline_scroll_x: 0.0,
            timeline_bounds: Rc::new(Cell::new(Bounds::default())),
            timeline_hover_idx: None,
            timeline_drag_start_frame: None,
        }
    }
}

impl ViewportStore {
    pub fn set_zoom(&mut self, zoom: f32) {
        self.canvas_zoom = zoom.clamp(1.0, 8.0);
    }

    pub fn adjust_zoom(&mut self, factor: f32) {
        self.set_zoom(self.canvas_zoom * factor);
    }

    #[inline]
    pub fn max_timeline_scroll(&self, total_width: f32) -> f32 {
        let vw: f32 = self.timeline_bounds.get().size.width.into();
        (total_width - vw.max(0.0)).max(0.0)
    }

    pub fn scroll_timeline_by(&mut self, delta_px: f32, total_width: f32) {
        let max_scroll = self.max_timeline_scroll(total_width);
        self.timeline_scroll_x = (self.timeline_scroll_x + delta_px).clamp(0.0, max_scroll);
    }

    pub fn ensure_timeline_item_visible(&mut self, x0: f32, x1: f32, total_width: f32) {
        let vw: f32 = self.timeline_bounds.get().size.width.into();
        if vw <= 1.0 {
            return;
        }
        let max_scroll = self.max_timeline_scroll(total_width);
        let pad = 24.0f32;
        if x0 < self.timeline_scroll_x + pad {
            self.timeline_scroll_x = (x0 - pad).clamp(0.0, max_scroll);
        } else if x1 > self.timeline_scroll_x + vw - pad {
            self.timeline_scroll_x = (x1 - vw + pad).clamp(0.0, max_scroll);
        }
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

        let scroll_x = self
            .timeline_scroll_x
            .clamp(0.0, (total_width - vw).max(0.0));
        let content_x = (mx - ox) + scroll_x;

        let index = spans.partition_point(|&(_, right)| right + 2. < content_x);
        spans
            .get(index)
            .and_then(|&(left, _)| (left - 2. <= content_x).then_some(index))
    }

    /// Map a window mouse position inside the video viewport onto exact decoded pixel `(x, y)`,
    /// accounting for `ObjectFit::Contain` letterbox/pillarbox margins and `canvas_zoom`.
    pub fn map_window_pos_to_pixel(
        &self,
        dims: (u32, u32),
        pos: Point<Pixels>,
    ) -> Option<(u32, u32)> {
        let (frame_w, frame_h) = dims;
        if frame_w == 0 || frame_h == 0 {
            return None;
        }
        let bounds = self.viewport_bounds.get();
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        if vw <= 1.0 || vh <= 1.0 {
            return None;
        }

        let origin_x: f32 = bounds.origin.x.into();
        let origin_y: f32 = bounds.origin.y.into();
        let mx: f32 = pos.x.into();
        let my: f32 = pos.y.into();

        if mx < origin_x || mx > origin_x + vw || my < origin_y || my > origin_y + vh {
            return None;
        }

        let base_scale = (vw / frame_w as f32).min(vh / frame_h as f32);
        let disp_w = frame_w as f32 * base_scale * self.canvas_zoom;
        let disp_h = frame_h as f32 * base_scale * self.canvas_zoom;
        let img_left = origin_x + (vw - disp_w) * 0.5;
        let img_top = origin_y + (vh - disp_h) * 0.5;

        let rel_x = ((mx - img_left) / disp_w).clamp(0.0, 0.999_99);
        let rel_y = ((my - img_top) / disp_h).clamp(0.0, 0.999_99);
        Some((
            (rel_x * frame_w as f32).floor() as u32,
            (rel_y * frame_h as f32).floor() as u32,
        ))
    }

    /// Convert `probe_coord` back into normalized `(u, v)` `[0.0..1.0]` inside the viewport box.
    pub fn probe_normalized_viewport_pos(&self, dims: (u32, u32)) -> Option<(f32, f32)> {
        let (frame_w, frame_h) = dims;
        let bounds = self.viewport_bounds.get();
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        if vw <= 1.0 || vh <= 1.0 || frame_w == 0 || frame_h == 0 {
            return None;
        }
        let base_scale = (vw / frame_w as f32).min(vh / frame_h as f32);
        let disp_w = frame_w as f32 * base_scale * self.canvas_zoom;
        let disp_h = frame_h as f32 * base_scale * self.canvas_zoom;
        let img_left = (vw - disp_w) * 0.5;
        let img_top = (vh - disp_h) * 0.5;

        let px_x = (self.probe_coord.0.min(frame_w - 1) as f32 + 0.5) / frame_w as f32;
        let px_y = (self.probe_coord.1.min(frame_h - 1) as f32 + 0.5) / frame_h as f32;
        let vx = (img_left + px_x * disp_w) / vw;
        let vy = (img_top + px_y * disp_h) / vh;
        if (0.0..=1.0).contains(&vx) && (0.0..=1.0).contains(&vy) {
            Some((vx, vy))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Bounds, point, px, size};

    use super::*;

    #[test]
    fn viewport_maps_window_pos_to_pixel_coordinates() {
        let viewport = ViewportStore::default();
        viewport.viewport_bounds.set(Bounds {
            origin: point(px(100.0), px(50.0)),
            size: size(px(640.0), px(480.0)),
        });
        let dims = (320, 180);
        assert_eq!(
            viewport.map_window_pos_to_pixel(dims, point(px(420.0), px(290.0))),
            Some((160, 90))
        );
        assert_eq!(
            viewport.map_window_pos_to_pixel(dims, point(px(10.0), px(290.0))),
            None
        );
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

        // Scroll right by 180px (clamped to total_w - 200 = 188) -> rel_x = 95 maps to content_x = 275 -> Video #3 (268..384)
        vp.scroll_timeline_by(180.0, total_w);
        assert!((vp.timeline_scroll_x - 180.0).abs() < 1e-4);
        assert_eq!(
            vp.hit_test_timeline_items(&spans, total_w, point(px(115.0), px(40.0))),
            Some(3)
        );
    }
}
