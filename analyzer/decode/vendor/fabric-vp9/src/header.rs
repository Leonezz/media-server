//! The two frame headers: the uncompressed one, read bit by bit (specification section 6.2), and the compressed one,
//! read with the bool decoder (section 6.3), which changes the frame's probabilities. Some of what they set lasts
//! from frame to frame (the colour format, loop filter deltas and segmentation), and lives in [`HeaderState`].

use crate::Vp9Error;
use crate::bit_reader::BitReader;
use crate::bool_decoder::BoolDecoder;
use crate::probs::Probs;
use crate::tables;

/// The largest frame width or height this decoder takes.
pub const MAX_SIZE: u32 = 16384;

/// The interpolation filter value that means each block chooses its own.
pub const SWITCHABLE: u8 = 4;

/// `color_space` for RGB (sRGB), whose planes are G, B and R.
pub const CS_RGB: u8 = 7;

/// How samples are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorConfig {
    pub bit_depth: u8,
    pub color_space: u8,
    /// Full range (0 to the largest value) rather than studio swing.
    pub full_range: bool,
    pub ss_x: u8,
    pub ss_y: u8,
}

impl Default for ColorConfig {
    fn default() -> ColorConfig {
        ColorConfig {
            bit_depth: 8,
            color_space: 0,
            full_range: false,
            ss_x: 1,
            ss_y: 1,
        }
    }
}

/// Loop filter settings: the strength and sharpness of this frame, and the deltas, which last between frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoopFilter {
    pub level: u8,
    pub sharpness: u8,
    pub delta_enabled: bool,
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
}

impl Default for LoopFilter {
    fn default() -> LoopFilter {
        LoopFilter {
            level: 0,
            sharpness: 0,
            delta_enabled: true,
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0, 0],
        }
    }
}

/// Segment features.
pub const SEG_LVL_ALT_Q: usize = 0;
pub const SEG_LVL_ALT_L: usize = 1;
pub const SEG_LVL_REF_FRAME: usize = 2;
pub const SEG_LVL_SKIP: usize = 3;

/// Segmentation settings, which last between frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Segmentation {
    pub enabled: bool,
    pub update_map: bool,
    pub temporal_update: bool,
    /// The features' values are what to use rather than changes to the frame's own.
    pub abs_delta: bool,
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
    pub feature_enabled: [[bool; 4]; 8],
    pub feature_data: [[i16; 4]; 8],
}

impl Segmentation {
    /// Whether `feature` applies to `segment` (`seg_feature_active`).
    pub fn active(&self, segment: u8, feature: usize) -> bool {
        self.enabled && self.feature_enabled[usize::from(segment & 7)][feature]
    }

    pub fn data(&self, segment: u8, feature: usize) -> i16 {
        self.feature_data[usize::from(segment & 7)][feature]
    }
}

/// What lasts from one frame header to the next.
#[derive(Clone, Debug, Default)]
pub struct HeaderState {
    pub color: ColorConfig,
    pub loop_filter: LoopFilter,
    pub segmentation: Segmentation,
}

/// One frame's uncompressed header.
#[derive(Clone, Debug, Default)]
pub struct FrameHeader {
    pub profile: u8,
    /// The slot of a frame to show again, for a frame that only does that.
    pub show_existing_frame: Option<u8>,
    pub key_frame: bool,
    pub show_frame: bool,
    pub error_resilient: bool,
    pub intra_only: bool,
    pub reset_frame_context: u8,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; 3],
    /// By reference (last, golden and alt-ref at 1 to 3): whether it's a forward reference.
    pub sign_bias: [bool; 4],
    pub width: u32,
    pub height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub allow_high_precision_mv: bool,
    /// 0 to 3 ([`tables::SUBPEL_FILTERS`]' order), or [`SWITCHABLE`].
    pub interp_filter: u8,
    pub refresh_frame_context: bool,
    pub frame_parallel: bool,
    pub frame_context_idx: u8,
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_uv_dc: i8,
    pub delta_q_uv_ac: i8,
    pub lossless: bool,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    /// The compressed header's length.
    pub header_size: usize,
    /// The uncompressed header's length.
    pub uncompressed_size: usize,
}

impl FrameHeader {
    /// Whether the frame uses no other frame (`FrameIsIntra`).
    pub fn is_intra(&self) -> bool {
        self.key_frame || self.intra_only
    }
}

/// The size of a reference frame, if the slot holds one.
pub type RefSizes = [Option<(u32, u32)>; 8];

fn color_config(r: &mut BitReader, profile: u8, color: &mut ColorConfig) -> Result<(), Vp9Error> {
    color.bit_depth = if profile >= 2 {
        if r.bit()? { 12 } else { 10 }
    } else {
        8
    };
    color.color_space = r.f(3)? as u8;
    if color.color_space != CS_RGB {
        color.full_range = r.bit()?;
        if profile == 1 || profile == 3 {
            color.ss_x = r.f(1)? as u8;
            color.ss_y = r.f(1)? as u8;
            if color.ss_x == 1 && color.ss_y == 1 {
                return Err(Vp9Error::Corrupt(
                    "profiles 1 and 3 don't carry 4:2:0 video",
                ));
            }
            if r.bit()? {
                return Err(Vp9Error::Corrupt("a reserved bit is set"));
            }
        } else {
            color.ss_x = 1;
            color.ss_y = 1;
        }
    } else {
        color.full_range = true;
        if profile == 1 || profile == 3 {
            color.ss_x = 0;
            color.ss_y = 0;
            if r.bit()? {
                return Err(Vp9Error::Corrupt("a reserved bit is set"));
            }
        } else {
            return Err(Vp9Error::Corrupt("profiles 0 and 2 don't carry RGB video"));
        }
    }
    Ok(())
}

fn frame_size(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Vp9Error> {
    h.width = r.f(16)? + 1;
    h.height = r.f(16)? + 1;
    Ok(())
}

fn render_size(r: &mut BitReader, h: &mut FrameHeader) -> Result<(), Vp9Error> {
    if r.bit()? {
        h.render_width = r.f(16)? + 1;
        h.render_height = r.f(16)? + 1;
    } else {
        h.render_width = h.width;
        h.render_height = h.height;
    }
    Ok(())
}

fn sync_code(r: &mut BitReader) -> Result<(), Vp9Error> {
    if r.f(24)? != 0x49_83_42 {
        return Err(Vp9Error::Corrupt("a frame lacks its sync code"));
    }
    Ok(())
}

fn read_delta_q(r: &mut BitReader) -> Result<i8, Vp9Error> {
    Ok(if r.bit()? { r.s(4)? as i8 } else { 0 })
}

fn read_prob(r: &mut BitReader) -> Result<u8, Vp9Error> {
    Ok(if r.bit()? { r.f(8)? as u8 } else { 255 })
}

/// Reads an uncompressed header. `refs` gives the size of each reference slot, for frames that take their size
/// from one. Resets what a frame that stands alone resets (`setup_past_independence`) in `state`; the caller resets
/// the probabilities and the segmentation map.
pub fn read_uncompressed(
    data: &[u8],
    state: &mut HeaderState,
    refs: &RefSizes,
) -> Result<FrameHeader, Vp9Error> {
    let mut r = BitReader::new(data);
    let mut h = FrameHeader::default();
    if r.f(2)? != 2 {
        return Err(Vp9Error::Corrupt("a frame lacks its frame marker"));
    }
    let low = r.f(1)? as u8;
    let high = r.f(1)? as u8;
    h.profile = (high << 1) + low;
    if h.profile == 3 && r.bit()? {
        return Err(Vp9Error::Unsupported("it uses a profile above 3"));
    }
    if r.bit()? {
        h.show_existing_frame = Some(r.f(3)? as u8);
        h.show_frame = true;
        h.uncompressed_size = r.bytes_read();
        return Ok(h);
    }
    h.key_frame = !r.bit()?;
    h.show_frame = r.bit()?;
    h.error_resilient = r.bit()?;
    if h.key_frame {
        sync_code(&mut r)?;
        color_config(&mut r, h.profile, &mut state.color)?;
        frame_size(&mut r, &mut h)?;
        render_size(&mut r, &mut h)?;
        h.refresh_frame_flags = 0xff;
    } else {
        h.intra_only = if h.show_frame { false } else { r.bit()? };
        h.reset_frame_context = if h.error_resilient { 0 } else { r.f(2)? as u8 };
        if h.intra_only {
            sync_code(&mut r)?;
            if h.profile > 0 {
                color_config(&mut r, h.profile, &mut state.color)?;
            } else {
                state.color = ColorConfig {
                    bit_depth: 8,
                    color_space: 1,
                    full_range: false,
                    ss_x: 1,
                    ss_y: 1,
                };
            }
            h.refresh_frame_flags = r.f(8)? as u8;
            frame_size(&mut r, &mut h)?;
            render_size(&mut r, &mut h)?;
        } else {
            h.refresh_frame_flags = r.f(8)? as u8;
            for i in 0..3 {
                h.ref_frame_idx[i] = r.f(3)? as u8;
                h.sign_bias[1 + i] = r.bit()?;
            }
            let mut found = None;
            for i in 0..3 {
                if r.bit()? {
                    found = Some(i);
                    break;
                }
            }
            match found {
                Some(i) => {
                    let (w, h2) =
                        refs[usize::from(h.ref_frame_idx[i])].ok_or(Vp9Error::Corrupt(
                            "a frame takes its size from a reference frame it doesn't have",
                        ))?;
                    h.width = w;
                    h.height = h2;
                }
                None => frame_size(&mut r, &mut h)?,
            }
            render_size(&mut r, &mut h)?;
            h.allow_high_precision_mv = r.bit()?;
            h.interp_filter = if r.bit()? {
                SWITCHABLE
            } else {
                tables::LITERAL_TO_FILTER[r.f(2)? as usize]
            };
        }
    }
    if h.width > MAX_SIZE || h.height > MAX_SIZE {
        return Err(Vp9Error::Unsupported(
            "its frames are larger than 16384 pixels across or down",
        ));
    }
    if h.width as usize * h.height as usize > crate::MOST_PIXELS {
        return Err(Vp9Error::Unsupported(
            "frames larger than 8192 by 8192 pixels",
        ));
    }
    if h.error_resilient {
        h.refresh_frame_context = false;
        h.frame_parallel = true;
    } else {
        h.refresh_frame_context = r.bit()?;
        h.frame_parallel = r.bit()?;
    }
    h.frame_context_idx = r.f(2)? as u8;
    if h.is_intra() || h.error_resilient {
        // setup_past_independence, but for the probabilities and the segmentation map
        let seg = &mut state.segmentation;
        seg.feature_enabled = [[false; 4]; 8];
        seg.feature_data = [[0; 4]; 8];
        seg.abs_delta = false;
        let lf = &mut state.loop_filter;
        lf.delta_enabled = true;
        lf.ref_deltas = [1, 0, -1, -1];
        lf.mode_deltas = [0, 0];
        h.sign_bias = [false; 4];
    }
    // Loop filter
    let lf = &mut state.loop_filter;
    lf.level = r.f(6)? as u8;
    lf.sharpness = r.f(3)? as u8;
    lf.delta_enabled = r.bit()?;
    if lf.delta_enabled && r.bit()? {
        for delta in &mut lf.ref_deltas {
            if r.bit()? {
                *delta = r.s(6)? as i8;
            }
        }
        for delta in &mut lf.mode_deltas {
            if r.bit()? {
                *delta = r.s(6)? as i8;
            }
        }
    }
    // Quantization
    h.base_q_idx = r.f(8)? as u8;
    h.delta_q_y_dc = read_delta_q(&mut r)?;
    h.delta_q_uv_dc = read_delta_q(&mut r)?;
    h.delta_q_uv_ac = read_delta_q(&mut r)?;
    h.lossless =
        h.base_q_idx == 0 && h.delta_q_y_dc == 0 && h.delta_q_uv_dc == 0 && h.delta_q_uv_ac == 0;
    // Segmentation
    let seg = &mut state.segmentation;
    seg.update_map = false;
    seg.enabled = r.bit()?;
    if seg.enabled {
        seg.update_map = r.bit()?;
        if seg.update_map {
            for p in &mut seg.tree_probs {
                *p = read_prob(&mut r)?;
            }
            seg.temporal_update = r.bit()?;
            for i in 0..3 {
                seg.pred_probs[i] = if seg.temporal_update {
                    read_prob(&mut r)?
                } else {
                    255
                };
            }
        }
        if r.bit()? {
            seg.abs_delta = r.bit()?;
            for i in 0..8 {
                for j in 0..4 {
                    let mut value = 0i16;
                    let enabled = r.bit()?;
                    seg.feature_enabled[i][j] = enabled;
                    if enabled {
                        value = r.f(u32::from(tables::SEGMENTATION_FEATURE_BITS[j]))? as i16;
                        if tables::SEGMENTATION_FEATURE_SIGNED[j] == 1 && r.bit()? {
                            value = -value;
                        }
                    }
                    seg.feature_data[i][j] = value;
                }
            }
        }
    }
    // Tiles
    let sb64_cols = (h.width.div_ceil(8)).div_ceil(8);
    let mut min_log2 = 0;
    while (64u32 << min_log2) < sb64_cols {
        min_log2 += 1;
    }
    let mut max_log2 = 1;
    while (sb64_cols >> max_log2) >= 4 {
        max_log2 += 1;
    }
    max_log2 -= 1;
    h.tile_cols_log2 = min_log2;
    while h.tile_cols_log2 < max_log2 {
        if r.bit()? {
            h.tile_cols_log2 += 1;
        } else {
            break;
        }
    }
    h.tile_rows_log2 = r.f(1)? as u8;
    if h.tile_rows_log2 == 1 {
        h.tile_rows_log2 += r.f(1)? as u8;
    }
    h.header_size = r.f(16)? as usize;
    if h.header_size == 0 {
        return Err(Vp9Error::Corrupt("a frame's compressed header is empty"));
    }
    h.uncompressed_size = r.bytes_read();
    Ok(h)
}

/// `tx_mode` values.
pub const ONLY_4X4: u8 = 0;
pub const TX_MODE_SELECT: u8 = 4;

/// `reference_mode` values.
pub const SINGLE_REFERENCE: u8 = 0;
pub const COMPOUND_REFERENCE: u8 = 1;
pub const REFERENCE_MODE_SELECT: u8 = 2;

/// What the compressed header says besides new probabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CompressedHeader {
    pub tx_mode: u8,
    pub reference_mode: u8,
    /// The reference every compound block uses, and the two it chooses the other from.
    pub comp_fixed_ref: i8,
    pub comp_var_ref: [i8; 2],
}

/// Reads a probability change, if there is one (`diff_update_prob`).
fn diff_update_prob(d: &mut BoolDecoder, prob: &mut u8) {
    if !d.read(252) {
        return;
    }
    let delta = if !d.bit() {
        d.literal(4)
    } else if !d.bit() {
        d.literal(4) + 16
    } else if !d.bit() {
        d.literal(5) + 32
    } else {
        let v = d.literal(7);
        if v < 65 {
            v + 64
        } else {
            (v << 1) - 1 + u32::from(d.bit())
        }
    };
    let v = u32::from(tables::INV_MAP_TABLE[(delta as usize).min(254)]);
    let m = u32::from(*prob).saturating_sub(1);
    let recenter = |v: u32, m: u32| -> u32 {
        if v > 2 * m {
            v
        } else if v & 1 != 0 {
            m - ((v + 1) >> 1)
        } else {
            m + (v >> 1)
        }
    };
    let p = if (m << 1) <= 255 {
        1 + recenter(v, m)
    } else {
        255 - recenter(v, 254 - m)
    };
    *prob = p.clamp(1, 255) as u8;
}

fn update_mv_prob(d: &mut BoolDecoder, prob: &mut u8) {
    if d.read(252) {
        *prob = ((d.literal(7) << 1) | 1) as u8;
    }
}

/// Reads the compressed header into `probs`.
pub fn read_compressed(
    d: &mut BoolDecoder,
    h: &FrameHeader,
    probs: &mut Probs,
) -> CompressedHeader {
    let tx_mode = if h.lossless {
        ONLY_4X4
    } else {
        let mut m = d.literal(2) as u8;
        if m == 3 {
            m += d.literal(1) as u8;
        }
        m
    };
    let mut c = CompressedHeader {
        tx_mode,
        ..CompressedHeader::default()
    };
    if c.tx_mode == TX_MODE_SELECT {
        // Only the nodes each largest size has: 1, 2 and 3
        for (tx, nodes) in [(1, 1), (2, 2), (3, 3)] {
            for ctx in &mut probs.tx[tx] {
                for p in &mut ctx[..nodes] {
                    diff_update_prob(d, p);
                }
            }
        }
    }
    let max_tx = tables::TX_MODE_TO_BIGGEST_TX_SIZE[usize::from(c.tx_mode)];
    for coef in probs.coef.iter_mut().take(usize::from(max_tx) + 1) {
        if d.literal(1) == 1 {
            for plane in coef {
                for reference in plane {
                    for (k, band) in reference.iter_mut().enumerate() {
                        for ctx in band.iter_mut().take(if k == 0 { 3 } else { 6 }) {
                            for p in ctx {
                                diff_update_prob(d, p);
                            }
                        }
                    }
                }
            }
        }
    }
    for p in &mut probs.skip {
        diff_update_prob(d, p);
    }
    if !h.is_intra() {
        for ctx in &mut probs.inter_mode {
            for p in ctx {
                diff_update_prob(d, p);
            }
        }
        if h.interp_filter == SWITCHABLE {
            for ctx in &mut probs.interp_filter {
                for p in ctx {
                    diff_update_prob(d, p);
                }
            }
        }
        for p in &mut probs.is_inter {
            diff_update_prob(d, p);
        }
        // The reference mode, and which references compound prediction uses
        let bias = h.sign_bias;
        let compound_allowed = bias[2] != bias[1] || bias[3] != bias[1];
        c.reference_mode = if compound_allowed && d.literal(1) == 1 {
            if d.literal(1) == 1 {
                REFERENCE_MODE_SELECT
            } else {
                COMPOUND_REFERENCE
            }
        } else {
            SINGLE_REFERENCE
        };
        if bias[1] == bias[2] {
            c.comp_fixed_ref = 3;
            c.comp_var_ref = [1, 2];
        } else if bias[1] == bias[3] {
            c.comp_fixed_ref = 2;
            c.comp_var_ref = [1, 3];
        } else {
            c.comp_fixed_ref = 1;
            c.comp_var_ref = [2, 3];
        }
        if c.reference_mode == REFERENCE_MODE_SELECT {
            for p in &mut probs.comp_mode {
                diff_update_prob(d, p);
            }
        }
        if c.reference_mode != COMPOUND_REFERENCE {
            for ctx in &mut probs.single_ref {
                diff_update_prob(d, &mut ctx[0]);
                diff_update_prob(d, &mut ctx[1]);
            }
        }
        if c.reference_mode != SINGLE_REFERENCE {
            for p in &mut probs.comp_ref {
                diff_update_prob(d, p);
            }
        }
        for ctx in &mut probs.y_mode {
            for p in ctx {
                diff_update_prob(d, p);
            }
        }
        for ctx in &mut probs.partition {
            for p in ctx {
                diff_update_prob(d, p);
            }
        }
        // Motion vector probabilities
        for p in &mut probs.mv_joint {
            update_mv_prob(d, p);
        }
        for i in 0..2 {
            update_mv_prob(d, &mut probs.mv_sign[i]);
            for p in &mut probs.mv_class[i] {
                update_mv_prob(d, p);
            }
            update_mv_prob(d, &mut probs.mv_class0_bit[i]);
            for p in &mut probs.mv_bits[i] {
                update_mv_prob(d, p);
            }
        }
        for i in 0..2 {
            for ctx in &mut probs.mv_class0_fr[i] {
                for p in ctx {
                    update_mv_prob(d, p);
                }
            }
            for p in &mut probs.mv_fr[i] {
                update_mv_prob(d, p);
            }
        }
        if h.allow_high_precision_mv {
            for i in 0..2 {
                update_mv_prob(d, &mut probs.mv_class0_hp[i]);
                update_mv_prob(d, &mut probs.mv_hp[i]);
            }
        }
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bool_decoder::writer::Writer;

    /// Writes bits, most significant first.
    struct Bits(Vec<u8>, usize);

    impl Bits {
        fn put(&mut self, n: u32, v: u32) -> &mut Bits {
            for i in (0..n).rev() {
                if self.1.is_multiple_of(8) {
                    self.0.push(0);
                }
                if v >> i & 1 != 0 {
                    *self.0.last_mut().unwrap() |= 0x80 >> (self.1 % 8);
                }
                self.1 += 1;
            }
            self
        }
    }

    /// A profile 0 key frame header for a `w` x `h` frame, with two tile columns if `two_tiles` and it's wide enough.
    fn key_frame_header(w: u32, h: u32, two_tiles: bool) -> Vec<u8> {
        let mut b = Bits(Vec::new(), 0);
        // Frame marker, profile 0, not show-existing, key frame, shown, not error resilient
        b.put(2, 2)
            .put(2, 0)
            .put(1, 0)
            .put(1, 0)
            .put(1, 1)
            .put(1, 0);
        // Sync code, BT.601 studio swing, the size, render size the same
        b.put(24, 0x49_83_42)
            .put(3, 1)
            .put(1, 0)
            .put(16, w - 1)
            .put(16, h - 1)
            .put(1, 0);
        // Refresh the context, not frame parallel, context 0
        b.put(1, 1).put(1, 0).put(2, 0);
        // Loop filter level 10, sharpness 2, deltas on and updated: ref delta 1 changed to -3, no mode deltas
        b.put(6, 10).put(3, 2).put(1, 1).put(1, 1);
        b.put(1, 0)
            .put(1, 1)
            .put(6, 3)
            .put(1, 1)
            .put(1, 0)
            .put(1, 0)
            .put(1, 0)
            .put(1, 0);
        // Base quantizer 60, Y DC delta +2, no others
        b.put(8, 60)
            .put(1, 1)
            .put(4, 2)
            .put(1, 0)
            .put(1, 0)
            .put(1, 0);
        // No segmentation; the tile columns (a bit asking for more only when 8 superblocks wide or more), one row
        b.put(1, 0);
        if w.div_ceil(64) >= 8 {
            b.put(1, u32::from(two_tiles));
        }
        b.put(1, 0);
        // Compressed header size
        b.put(16, 7);
        b.0
    }

    #[test]
    fn a_key_frame_header_reads_back() {
        let mut state = HeaderState::default();
        let data = key_frame_header(352, 288, false);
        let h = read_uncompressed(&data, &mut state, &[None; 8]).unwrap();
        assert!(h.key_frame && h.show_frame && h.is_intra() && !h.error_resilient);
        assert_eq!(
            (h.width, h.height, h.render_width, h.render_height),
            (352, 288, 352, 288)
        );
        assert_eq!(
            state.color,
            ColorConfig {
                bit_depth: 8,
                color_space: 1,
                full_range: false,
                ss_x: 1,
                ss_y: 1
            }
        );
        assert_eq!(
            (state.loop_filter.level, state.loop_filter.sharpness),
            (10, 2)
        );
        assert_eq!(state.loop_filter.ref_deltas, [1, -3, -1, -1]);
        assert_eq!((h.base_q_idx, h.delta_q_y_dc, h.lossless), (60, 2, false));
        assert_eq!(
            (h.tile_cols_log2, h.tile_rows_log2, h.header_size),
            (0, 0, 7)
        );
        assert_eq!(h.refresh_frame_flags, 0xff);
        assert!(h.refresh_frame_context && !h.frame_parallel);
        assert_eq!(h.uncompressed_size, data.len());
    }

    #[test]
    fn wide_frames_may_have_tile_columns_and_huge_ones_are_refused() {
        // 512 wide is 8 superblocks: up to 2 tile columns
        let mut state = HeaderState::default();
        for two in [false, true] {
            let h =
                read_uncompressed(&key_frame_header(512, 64, two), &mut state, &[None; 8]).unwrap();
            assert_eq!((h.tile_cols_log2, h.header_size), (u8::from(two), 7));
        }
        let big = key_frame_header(16385, 16, false);
        assert!(matches!(
            read_uncompressed(&big, &mut state, &[None; 8]),
            Err(Vp9Error::Unsupported(_))
        ));
    }

    #[test]
    fn show_existing_and_damaged_headers() {
        let mut state = HeaderState::default();
        // Marker, profile 0, show existing slot 5
        let h = read_uncompressed(&[0b1000_1101, 0b0100_0000], &mut state, &[None; 8]).unwrap();
        assert_eq!(h.show_existing_frame, Some(5));
        assert_eq!(h.uncompressed_size, 1);
        assert!(matches!(
            read_uncompressed(&[0x00], &mut state, &[None; 8]),
            Err(Vp9Error::Corrupt(_))
        ));
        let data = key_frame_header(64, 64, false);
        for n in 0..data.len() {
            assert!(
                read_uncompressed(&data[..n], &mut state, &[None; 8]).is_err(),
                "{n} bytes"
            );
        }
        // An inter frame taking its size from an empty slot
        let mut b = Bits(Vec::new(), 0);
        b.put(2, 2)
            .put(2, 0)
            .put(1, 0)
            .put(1, 1)
            .put(1, 1)
            .put(1, 0)
            .put(2, 0)
            .put(8, 1);
        b.put(3, 0)
            .put(1, 0)
            .put(3, 1)
            .put(1, 0)
            .put(3, 2)
            .put(1, 0)
            .put(1, 1);
        assert!(matches!(
            read_uncompressed(&b.0, &mut state, &[None; 8]),
            Err(Vp9Error::Corrupt(_))
        ));
    }

    #[test]
    fn probability_updates_recenter_on_the_old_value() {
        // update_prob, then the first subexponential range (a 4-bit value): delta 3 maps to 46, which is larger
        // than twice 9 (the old 10 less one), so the new probability is 1 + 46
        let mut w = Writer::new();
        w.write(252, true);
        w.write(128, false);
        w.literal(4, 3);
        // No update for the second
        w.write(252, false);
        let data = w.finish();
        let mut d = BoolDecoder::new(&data);
        let (mut a, mut b) = (10u8, 200u8);
        diff_update_prob(&mut d, &mut a);
        diff_update_prob(&mut d, &mut b);
        assert_eq!((a, b), (47, 200));
    }

    #[test]
    fn the_compressed_header_of_a_lossless_key_frame() {
        // Lossless: no transform mode is read. No coefficient updates (one bit for 4x4), no skip updates.
        let mut w = Writer::new();
        w.literal(1, 0);
        for _ in 0..3 {
            w.write(252, false);
        }
        let data = w.finish();
        let h = FrameHeader {
            key_frame: true,
            lossless: true,
            ..FrameHeader::default()
        };
        let mut probs = Probs::default();
        let c = read_compressed(&mut BoolDecoder::new(&data), &h, &mut probs);
        assert_eq!(c.tx_mode, ONLY_4X4);
        assert_eq!(probs, Probs::default());
    }
}
