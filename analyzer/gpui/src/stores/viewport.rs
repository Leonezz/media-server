use std::{cell::Cell, rc::Rc};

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
}
