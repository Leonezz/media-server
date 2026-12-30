//! SPS geometry and subpicture ID mapping (§7.4.3.4). All checks are
//! bounded by the number of subpictures, independently of picture area.
use super::{pps::MAX_SLICES, ue_max};
use crate::{VvcCodecError, VvcCodecResult, VvcSpsPrefix};
use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "subpicture", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
pub struct VvcSubpicture {
    /// Left CTU coordinate, including inferred positions.
    #[wire(domain = Numeric)]
    pub sps_subpic_ctu_top_left_x: u32,
    /// Top CTU coordinate, including inferred positions.
    #[wire(domain = Numeric)]
    pub sps_subpic_ctu_top_left_y: u32,
    /// Width in CTUs minus one, including inferred extents.
    #[wire(domain = Numeric)]
    pub sps_subpic_width_minus1: u32,
    /// Height in CTUs minus one, including inferred extents.
    #[wire(domain = Numeric)]
    pub sps_subpic_height_minus1: u32,
    /// Treat as a picture outside in-loop filtering.
    #[wire(domain = Flag)]
    pub sps_subpic_treated_as_pic_flag: Option<bool>,
    /// Allow filtering across the subpicture boundary.
    #[wire(domain = Flag)]
    pub sps_loop_filter_across_subpic_enabled_flag: Option<bool>,
}

impl VvcSubpicture {
    /// Left, top, right and bottom CTU bounds, with exclusive end positions.
    pub(crate) fn bounds(&self) -> [u32; 4] {
        let x = self.sps_subpic_ctu_top_left_x;
        let y = self.sps_subpic_ctu_top_left_y;
        [
            x,
            y,
            x + self.sps_subpic_width_minus1 + 1,
            y + self.sps_subpic_height_minus1 + 1,
        ]
    }

    // In a non-overlapping layout, shared edge lengths can be summed
    // directly. Entire top and left edges must already exist.
    fn check(&self, previous: &[Self], prefix: &VvcSpsPrefix) -> VvcCodecResult<()> {
        let [x, y, r, b] = self.bounds();
        let mut top = 0;
        let mut left = 0;
        for prior in previous {
            let [px, py, pr, pb] = prior.bounds();
            let common_x = r.min(pr).saturating_sub(x.max(px));
            let common_y = b.min(pb).saturating_sub(y.max(py));
            if common_x != 0 && common_y != 0 {
                return Err(VvcCodecError::picture("overlapping subpictures"));
            }
            if y == pb {
                top += common_x;
            }
            if x == pr {
                left += common_y;
            }
        }
        if (x != 0 && left != b - y) || (y != 0 && top != r - x) {
            return Err(VvcCodecError::picture(
                "subpicture precedes a top or left neighbour",
            ));
        }
        if let Some(win) = prefix.conformance_window {
            let (u, v) = prefix.sps_chroma_format_idc.units();
            let scale = |n: u32| u64::from(n) << (prefix.sps_log2_ctu_size_minus5 + 5);
            if scale(x)
                >= u64::from(
                    prefix.sps_pic_width_max_in_luma_samples - win.sps_conf_win_right_offset * u,
                )
                || scale(r) <= u64::from(win.sps_conf_win_left_offset * u)
                || scale(y)
                    >= u64::from(
                        prefix.sps_pic_height_max_in_luma_samples
                            - win.sps_conf_win_bottom_offset * v,
                    )
                || scale(b) <= u64::from(win.sps_conf_win_top_offset * v)
            {
                return Err(VvcCodecError::picture(
                    "subpicture outside conformance window",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "subpicture_layout", spec = media_standards::H266_V4, syntax = "7.3.2.4", semantics = "7.4.3.4")]
#[wire_transient(sps_num_subpics_minus1, domain = Numeric, doc = "Number of subpictures minus one.")]
#[wire_transient(
    sps_subpic_id_mapping_present_flag,
    domain = Flag,
    doc = "Subpicture IDs are signalled in the SPS."
)]
#[wire_scope(mapping, doc = "One SPS subpicture ID.")]
pub struct VvcSubpictureLayout {
    /// Picture boundaries for all subpictures with no cross-boundary filtering.
    #[wire(domain = Flag)]
    pub sps_independent_subpics_flag: Option<bool>,
    /// Derive a uniform grid using the first subpicture's dimensions.
    #[wire(domain = Flag)]
    pub sps_subpic_same_size_flag: Option<bool>,
    #[wire(skip)]
    pub regions: Vec<VvcSubpicture>,
    /// Subpicture ID bit count minus one.
    #[wire(domain = Numeric)]
    pub sps_subpic_id_len_minus1: u8,
    /// Require explicit IDs in either the SPS or the PPS.
    #[wire(domain = Flag)]
    pub sps_subpic_id_mapping_explicitly_signalled_flag: bool,
    /// Explicit IDs in subpicture order when signalled in the SPS.
    #[wire(domain = Identifier)]
    pub sps_subpic_id: Vec<u16>,
}

impl VvcSubpictureLayout {
    pub(super) fn decode(b: &mut impl BitCursor, prefix: &VvcSpsPrefix) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let ctu = 1 << (prefix.sps_log2_ctu_size_minus5 + 5);
        let width = prefix.sps_pic_width_max_in_luma_samples.div_ceil(ctu);
        let height = prefix.sps_pic_height_max_in_luma_samples.div_ceil(ctu);
        let n = ue_max(
            b,
            f.sps_num_subpics_minus1,
            width.saturating_mul(height).min(MAX_SLICES) - 1,
        )? + 1;
        let independent = (n > 1)
            .then(|| b.bit(f.sps_independent_subpics_flag))
            .transpose()?;
        let uniform = (n > 1)
            .then(|| b.bit(f.sps_subpic_same_size_flag))
            .transpose()?;
        let mut regions: Vec<VvcSubpicture> = Vec::with_capacity(n as usize);
        let mut covered = 0_u64;
        for i in 0..n {
            let region = b.scope_indexed(VvcSubpicture::SCHEMA.root, i, |b| {
                let f = &VvcSubpicture::F;
                let (x, y, w, h) = if i != 0 && uniform == Some(true) {
                    let [_, _, w, h] = regions[0].bounds();
                    let cols = width / w;
                    ((i % cols) * w, (i / cols) * h, w, h)
                } else {
                    let mut coord = |field, limit: u32, max: u32, present: bool, inferred| {
                        if !present || limit == 1 {
                            return Ok(inferred);
                        }
                        b.try_map_bits(field, (limit - 1).ilog2() + 1, |v| {
                            if v <= u64::from(max) {
                                Ok(v as u32)
                            } else {
                                Err(VvcCodecError::invalid(field, v))
                            }
                        })
                    };
                    let x = coord(f.sps_subpic_ctu_top_left_x, width, width - 1, i != 0, 0)?;
                    let y = coord(f.sps_subpic_ctu_top_left_y, height, height - 1, i != 0, 0)?;
                    let w = coord(
                        f.sps_subpic_width_minus1,
                        width,
                        width - x - 1,
                        i + 1 < n,
                        width - x - 1,
                    )? + 1;
                    let h = coord(
                        f.sps_subpic_height_minus1,
                        height,
                        height - y - 1,
                        i + 1 < n,
                        height - y - 1,
                    )? + 1;
                    if uniform == Some(true)
                        && (!width.is_multiple_of(w)
                            || !height.is_multiple_of(h)
                            || u64::from(width / w) * u64::from(height / h) != u64::from(n))
                    {
                        return Err(VvcCodecError::picture(
                            "uniform subpicture grid does not cover the picture",
                        ));
                    }
                    (x, y, w, h)
                };
                let signal = independent == Some(false);
                let region = VvcSubpicture {
                    sps_subpic_ctu_top_left_x: x,
                    sps_subpic_ctu_top_left_y: y,
                    sps_subpic_width_minus1: w - 1,
                    sps_subpic_height_minus1: h - 1,
                    sps_subpic_treated_as_pic_flag: signal
                        .then(|| b.bit(f.sps_subpic_treated_as_pic_flag))
                        .transpose()?,
                    sps_loop_filter_across_subpic_enabled_flag: signal
                        .then(|| b.bit(f.sps_loop_filter_across_subpic_enabled_flag))
                        .transpose()?,
                };
                if uniform != Some(true) || prefix.conformance_window.is_some() {
                    region.check(&regions, prefix)?;
                }
                covered += u64::from(w) * u64::from(h);
                Ok(region)
            })?;
            regions.push(region);
        }
        if covered != u64::from(width) * u64::from(height) {
            return Err(VvcCodecError::picture("unassigned subpicture area"));
        }
        let len = b.try_map_ue(f.sps_subpic_id_len_minus1, |v| {
            if v > 15 || (1_u32 << (v + 1)) < n {
                Err(VvcCodecError::invalid(f.sps_subpic_id_len_minus1, v))
            } else {
                Ok(v as u8)
            }
        })?;
        let explicit = b.bit(f.sps_subpic_id_mapping_explicitly_signalled_flag)?;
        let ids = if explicit && b.bit(f.sps_subpic_id_mapping_present_flag)? {
            read_ids(b, f.mapping, f.sps_subpic_id, n, len)?
        } else {
            Vec::new()
        };
        Ok(Self {
            sps_independent_subpics_flag: independent,
            sps_subpic_same_size_flag: uniform,
            regions,
            sps_subpic_id_len_minus1: len,
            sps_subpic_id_mapping_explicitly_signalled_flag: explicit,
            sps_subpic_id: ids,
        })
    }

    pub(super) fn pps_mapping(&self) -> bool {
        self.sps_subpic_id_mapping_explicitly_signalled_flag && self.sps_subpic_id.is_empty()
    }
}

pub(super) fn read_ids(
    b: &mut impl BitCursor,
    scope: ScopeSpec,
    field: FieldSpec,
    count: u32,
    len_minus1: u8,
) -> VvcCodecResult<Vec<u16>> {
    let mut ids = Vec::with_capacity(count as usize);
    for i in 0..count {
        let id = b.scope_indexed(scope, i, |b| {
            b.try_map_bits(field, u32::from(len_minus1) + 1, |v| {
                if ids.contains(&(v as u16)) {
                    Err(VvcCodecError::invalid(field, v))
                } else {
                    Ok(v as u16)
                }
            })
        })?;
        ids.push(id);
    }
    Ok(ids)
}
