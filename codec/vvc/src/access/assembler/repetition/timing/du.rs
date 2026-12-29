//! H.266 D.5.2. Bound the distance between visible DUI indices by
//! the number of VCL NALs that could occur between them for this target.
//! C.1 permits additional DUI messages supplied through other means.

use super::Ols;
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNaluHeader, VvcNaluType,
    annexb::MAX_ANNEX_B_UNITS,
};
use codec_h26x::{VvcDecodingUnitLayout, VvcDecodingUnitPrefix};
use std::collections::{HashMap, HashSet};

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;
const _: () = assert!(MAX_ANNEX_B_UNITS <= u16::MAX as usize);

/// Compact references into the RBSP already checked for D.2.2. One per
/// physical DUI, independent of the number of target operation points.
pub(super) struct Pending {
    pub(super) offset: u32,
    pub(super) size: u32,
    pub(super) value: usize,
    pub(super) prefix: VvcDecodingUnitPrefix,
}

#[derive(Default)]
pub(super) struct Decoder {
    // Content::intern compares all original payload bytes. An exact
    // duplicate in this AU never needs a second reading of the same layout.
    parsed: HashSet<(usize, u8, VvcDecodingUnitLayout)>,
}

impl Decoder {
    pub(super) fn check(
        &mut self,
        du: &Pending,
        rbsp: &[u8],
        layout: VvcDecodingUnitLayout,
        tid: u8,
    ) -> VvcCodecResult<()> {
        if self.parsed.insert((du.value, tid, layout)) {
            let start = du.offset as usize;
            // The range was validated by payload() before interning.
            du.prefix
                .decode_delays(&rbsp[start..start + du.size as usize], layout, tid)?;
        }
        Ok(())
    }
}

/// Count the physical prefix once. Every VCL in an AU has the same
/// TemporalId. C.6 steps 3 and 4 can leave different prefixes per OLS.
/// A subpicture extraction can only reduce these upper bounds further.
pub(super) struct Prefix {
    total: u16,
    seen: u64,
    all: [u16; LAYERS],
    immediate: [u16; LAYERS],
}

impl Prefix {
    pub(super) fn new() -> Self {
        Self {
            total: 0,
            seen: 0,
            all: [0; LAYERS],
            immediate: [0; LAYERS],
        }
    }

    pub(super) fn vcl(&mut self, h: VvcNaluHeader, delayed_gdr: bool) {
        let layer = usize::from(h.nuh_layer_id.get());
        self.seen |= 1u64 << layer;
        self.total += 1;
        self.all[layer] += 1;
        // A header-only survey cannot prove a nonzero recovery count.
        if h.nal_unit_type.is_irap() || (h.nal_unit_type == VvcNaluType::GdrNut && !delayed_gdr) {
            self.immediate[layer] += 1;
        }
    }

    pub(super) fn before(&self, ols: Option<&Ols>, tid: u8) -> Option<u16> {
        let Some(ols) = ols else {
            return Some(self.total);
        };
        let ordinary = ols.ordinary[usize::from(tid)];
        if ordinary == 0 {
            // No output layer reaches this TemporalId in this OLS.
            return None;
        }
        let mut layers = self.seen & ols.layers;
        let mut count = 0;
        while layers != 0 {
            let layer = layers.trailing_zeros() as usize;
            count += if ordinary & (1u64 << layer) != 0 {
                self.all[layer]
            } else {
                self.immediate[layer]
            };
            layers &= layers - 1;
        }
        Some(count)
    }
}

#[derive(Clone, Copy, Default)]
struct Mark {
    index: u32,
    before: u16,
}

impl Mark {
    fn follows(self, old: Self) -> bool {
        self.before >= old.before
            && self
                .index
                .checked_sub(old.index)
                .is_some_and(|delta| delta <= u32::from(self.before - old.before))
    }
}

#[derive(Default)]
pub(super) struct Sequence {
    whole: Mark,
    parts: HashMap<u16, Mark>,
}

impl Sequence {
    pub(super) fn observe(&mut self, ids: &[u16], index: u32, before: u16) -> VvcCodecResult<()> {
        let next = Mark { index, before };
        let mismatch = || VvcCodecError::picture("DUI index inconsistent with preceding VCL NALs");
        if ids.is_empty() {
            // A whole declaration supersedes every local one. Drop the
            // table too, so a formerly large capacity is scanned only once.
            if !next.follows(self.whole)
                || !std::mem::take(&mut self.parts)
                    .into_values()
                    .all(|old| next.follows(old))
            {
                return Err(mismatch());
            }
            self.whole = next;
        } else {
            for &id in ids {
                if !next.follows(self.parts.insert(id, next).unwrap_or(self.whole)) {
                    return Err(mismatch());
                }
            }
        }
        // Even a repeated index moves the anchor. Its prefix SEI belongs
        // to the next VCL (§3.10), in the same DU as that declaration.
        Ok(())
    }
}
