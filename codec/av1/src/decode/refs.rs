//! The eight reference frame slots (section 7.20): each decoded frame's samples and the state later frames
//! load from it (CDFs, motion vectors, segmentation, loop filter deltas, global motion, film grain).

use std::sync::Arc;

use crate::decode::cdfs::Cdfs;
use crate::decode::frame::{FrameBuf, Mv};
use crate::decode::frame_header::{
    DEFAULT_LF_REF_DELTAS, FilmGrainParams, SegmentFeatures, default_gm_params,
};

/// What a decoded frame keeps that's too big to copy into each slot it's saved in.
pub struct SavedFrame {
    pub buf: Arc<FrameBuf>,
    /// `SavedRefFrames` and `SavedMvs`, per 4x4 block (`mi_cols` across).
    pub mf_ref_frames: Vec<i8>,
    pub mf_mvs: Vec<Mv>,
    pub segment_ids: Vec<u8>,
    pub cdfs: Box<Cdfs>,
}

/// One reference frame slot.
#[derive(Clone)]
pub struct RefSlot {
    pub valid: bool,
    pub showable: bool,
    pub frame_id: u32,
    pub upscaled_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub frame_type: u8,
    pub bit_depth: u8,
    pub subsampling: (bool, bool),
    pub order_hint: u32,
    pub saved_order_hints: [u32; 8],
    pub gm_params: [[i32; 6]; 8],
    pub loop_filter_ref_deltas: [i32; 8],
    pub loop_filter_mode_deltas: [i32; 2],
    pub seg: SegmentFeatures,
    pub film_grain: FilmGrainParams,
    pub frame: Option<Arc<SavedFrame>>,
}

impl Default for RefSlot {
    fn default() -> RefSlot {
        RefSlot {
            valid: false,
            showable: false,
            frame_id: 0,
            upscaled_width: 0,
            frame_height: 0,
            render_width: 0,
            render_height: 0,
            mi_cols: 0,
            mi_rows: 0,
            frame_type: 0,
            bit_depth: 8,
            subsampling: (true, true),
            order_hint: 0,
            saved_order_hints: [0; 8],
            gm_params: default_gm_params(),
            loop_filter_ref_deltas: DEFAULT_LF_REF_DELTAS,
            loop_filter_mode_deltas: [0; 2],
            seg: SegmentFeatures::default(),
            film_grain: FilmGrainParams::default(),
            frame: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_slots_are_invalid_and_hold_the_defaults() {
        let s = RefSlot::default();
        assert!(!s.valid && s.frame.is_none());
        assert_eq!(s.gm_params[1][2], 1 << 16);
        assert_eq!(s.loop_filter_ref_deltas, [1, 0, 0, 0, -1, 0, -1, -1]);
    }
}
