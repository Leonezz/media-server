use std::{cell::Cell, ops::Range, rc::Rc};

use analyzer_app::TimelineAxisMode;
use analyzer_core::TimelineItem;
use analyzer_decode::ChannelView;
use gpui::{Bounds, Pixels, Point};

/// Ephemeral, high-frequency UI/viewport state local to the GPUI frontend.
///
/// Kept isolated from [`analyzer_app::WorkspaceEngine`] so 60Hz hover probing and zoom
/// changes only repaint the active stage panel and never leak UI ephemera into headless state.
pub struct ViewportStore {
    pub channel_view: ChannelView,
    pub probe_coord: (u32, u32),
    pub probe_locked: bool,
    pub canvas_zoom: f32,
    pub viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub show_histogram: bool,
    pub last_consumed_scroll_seq: u64,
    pub timeline_zoom: f32,
    pub timeline_pan: f32,
    pub timeline_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub timeline_hover_idx: Option<usize>,
    pub timeline_drag_start_frame: Option<usize>,
}

impl Default for ViewportStore {
    fn default() -> Self {
        Self {
            channel_view: ChannelView::Rgb,
            probe_coord: (96, 64),
            probe_locked: false,
            canvas_zoom: 1.0,
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
            show_histogram: false,
            last_consumed_scroll_seq: 0,
            timeline_zoom: 1.0,
            timeline_pan: 0.0,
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

    pub fn pan_timeline(&mut self, delta_fraction: f32) {
        if self.timeline_zoom <= 1.001 {
            self.timeline_pan = 0.0;
            return;
        }
        self.timeline_pan = (self.timeline_pan + delta_fraction).clamp(0.0, 1.0);
    }

    /// Zoom the timeline around a window horizontal coordinate (`window_x`), keeping the
    /// underlying timeline point beneath the pointer anchored in place.
    pub fn zoom_timeline_at(&mut self, factor: f32, window_x: Pixels) {
        let bounds = self.timeline_bounds.get();
        let ox: f32 = bounds.origin.x.into();
        let vw: f32 = bounds.size.width.into();
        let anchor_v = if vw > 1.0 {
            ((f32::from(window_x) - ox) / vw).clamp(0.0, 1.0)
        } else {
            0.5
        };

        let old_z = self.timeline_zoom.max(1.0);
        let old_view_start = self.timeline_pan.clamp(0.0, 1.0) * (1.0 - 1.0 / old_z);
        let u_anchor = old_view_start + anchor_v / old_z;

        let new_z = (old_z * factor).clamp(1.0, 32.0);
        if new_z <= 1.001 {
            self.timeline_zoom = 1.0;
            self.timeline_pan = 0.0;
            return;
        }
        let max_start = 1.0 - 1.0 / new_z;
        let new_view_start = (u_anchor - anchor_v / new_z).clamp(0.0, max_start);
        self.timeline_zoom = new_z;
        self.timeline_pan = if max_start > 1e-6 {
            (new_view_start / max_start).clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    pub fn reset_timeline_view(&mut self) {
        self.timeline_zoom = 1.0;
        self.timeline_pan = 0.0;
    }

    /// Compute unscaled normalized `[v0, v1]` coordinates inside the zoomed/panned timeline
    /// viewport (before multiplying by pixel width).
    pub fn timeline_item_norm_span(
        &self,
        items: &[&TimelineItem],
        idx: usize,
        axis: TimelineAxisMode,
        span_us: &Range<i64>,
    ) -> (f32, f32) {
        timeline_item_norm_span_with_view(
            items,
            idx,
            axis,
            span_us,
            self.timeline_zoom,
            self.timeline_pan,
        )
    }

    /// Hit-test a window pointer coordinate against rendered timeline items.
    pub fn hit_test_timeline_items(
        &self,
        items: &[&TimelineItem],
        axis: TimelineAxisMode,
        span_us: &Range<i64>,
        pos: Point<Pixels>,
    ) -> Option<usize> {
        if items.is_empty() {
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
        let rel_x = mx - ox;

        let mut best: Option<(usize, f32)> = None;
        for i in 0..items.len() {
            let (x0, x1) = timeline_item_x_span_with_view(
                items,
                i,
                axis,
                span_us,
                vw,
                self.timeline_zoom,
                self.timeline_pan,
            );
            if x1 < 0.0 || x0 > vw {
                continue;
            }
            if rel_x >= x0 - 2.0 && rel_x <= x1 + 2.0 {
                let dist = (rel_x - (x0 + x1) * 0.5).abs();
                if best.is_none_or(|(_, d)| dist < d) {
                    best = Some((i, dist));
                }
            }
        }
        best.map(|(idx, _)| idx)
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

pub fn timeline_item_norm_span_with_view(
    items: &[&TimelineItem],
    idx: usize,
    axis: TimelineAxisMode,
    span_us: &Range<i64>,
    zoom: f32,
    pan: f32,
) -> (f32, f32) {
    let len = items.len().max(1);
    let item = items[idx];
    let (u0, u1) = match axis {
        TimelineAxisMode::IndexUniform => (idx as f32 / len as f32, (idx + 1) as f32 / len as f32),
        TimelineAxisMode::TimeProportional => {
            let total = (span_us.end - span_us.start).max(1) as f64;
            let a = ((item.timestamp_us - span_us.start) as f64 / total) as f32;
            let b = ((item.timestamp_us + item.duration_us - span_us.start) as f64 / total) as f32;
            (a.clamp(0.0, 1.0), b.clamp(0.0, 1.0))
        }
    };
    let z = zoom.max(1.0);
    let view_start = pan.clamp(0.0, 1.0) * (1.0 - 1.0 / z);
    ((u0 - view_start) * z, (u1 - view_start) * z)
}

pub fn timeline_item_x_span_with_view(
    items: &[&TimelineItem],
    idx: usize,
    axis: TimelineAxisMode,
    span_us: &Range<i64>,
    canvas_w: f32,
    zoom: f32,
    pan: f32,
) -> (f32, f32) {
    let (v0, v1) = timeline_item_norm_span_with_view(items, idx, axis, span_us, zoom, pan);
    let x0 = v0 * canvas_w;
    let x1 = (v1 * canvas_w).max(x0 + 2.0);
    (x0, x1)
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
        // Center of 640x480 box -> center pixel (160, 90)
        assert_eq!(
            viewport.map_window_pos_to_pixel(dims, point(px(420.0), px(290.0))),
            Some((160, 90))
        );
        // Outside viewport -> None
        assert_eq!(
            viewport.map_window_pos_to_pixel(dims, point(px(10.0), px(290.0))),
            None
        );
    }

    #[test]
    fn timeline_projection_and_hit_testing_work_across_axes_and_zoom() {
        use analyzer_core::{EntityAnchor, FrameId, TimelineItemCategory};

        let items_owned: Vec<TimelineItem> = (0..4)
            .map(|i| TimelineItem {
                anchor: EntityAnchor::Frame(FrameId(i as u32)),
                index: i,
                timestamp_us: (i as i64) * 25_000,
                duration_us: 25_000,
                byte_len: 1000 * (i + 1),
                category: TimelineItemCategory::Video,
                is_keyframe: i == 0,
                is_dtx: false,
                is_corrupted: false,
                is_error_propagated: false,
                has_issue: false,
                label: format!("#{i}"),
                track_id: None,
                frame_id: Some(FrameId(i as u32)),
                packet_id: None,
            })
            .collect();
        let refs: Vec<&TimelineItem> = items_owned.iter().collect();
        let span = 0..100_000;

        let mut vp = ViewportStore::default();
        vp.timeline_bounds.set(Bounds {
            origin: point(px(20.0), px(10.0)),
            size: size(px(400.0), px(64.0)),
        });

        let (v0, v1) = vp.timeline_item_norm_span(&refs, 1, TimelineAxisMode::IndexUniform, &span);
        assert!((v0 - 0.25).abs() < 1e-5);
        assert!((v1 - 0.50).abs() < 1e-5);

        // 4 uniform items across 400px -> item #1 spans [100, 200], window x = 150 hits #1
        assert_eq!(
            vp.hit_test_timeline_items(
                &refs,
                TimelineAxisMode::IndexUniform,
                &span,
                point(px(170.0), px(30.0))
            ),
            Some(1)
        );
        // Time-proportional produces same result for equal 25ms steps
        assert_eq!(
            vp.hit_test_timeline_items(
                &refs,
                TimelineAxisMode::TimeProportional,
                &span,
                point(px(370.0), px(30.0))
            ),
            Some(3)
        );
        // Zoom 2x & pan 1.0 shifts viewport to second half [200..400px -> 0..400px] -> hits #2/#3
        vp.zoom_timeline_at(2.0, px(20.0));
        vp.pan_timeline(1.0);
        assert_eq!(
            vp.hit_test_timeline_items(
                &refs,
                TimelineAxisMode::IndexUniform,
                &span,
                point(px(370.0), px(30.0))
            ),
            Some(3)
        );
    }

    #[test]
    fn viewport_cursor_anchored_timeline_zoom_preserves_anchor() {
        let mut vp = ViewportStore::default();
        vp.timeline_bounds.set(Bounds {
            origin: point(px(100.0), px(0.0)),
            size: size(px(400.0), px(80.0)),
        });

        // Anchor at 75% across the timeline (window x = 100 + 300 = 400).
        let anchor_x = px(400.0);
        vp.zoom_timeline_at(2.0, anchor_x);
        assert!((vp.timeline_zoom - 2.0).abs() < 1e-5);

        let view_start = vp.timeline_pan * (1.0 - 1.0 / vp.timeline_zoom);
        let u_at_anchor = view_start + 0.75 / vp.timeline_zoom;
        assert!(
            (u_at_anchor - 0.75).abs() < 1e-5,
            "anchored timeline coordinate u={u_at_anchor} should remain 0.75"
        );
    }
}
