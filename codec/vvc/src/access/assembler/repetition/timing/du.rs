//! H.266 D.5.2. Bound the distance between visible DUI indices by
//! the number of VCL NALs that could occur between them for this target.
//! C.1 permits additional DUI messages supplied through other means.

use super::{super::Target, Ols, picture};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNaluHeader, VvcNaluType,
    annexb::MAX_ANNEX_B_UNITS,
};
use codec_h26x::{VvcDecodingUnitLayout, VvcDecodingUnitPrefix};
use std::collections::{HashMap, hash_map::Entry};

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

#[derive(Clone, Copy)]
struct Facts {
    output: Option<u32>,
    nonzero: bool,
}

/// These are facts about the actual operation point, not its D.2.2
/// equivalence class. A local BP overrides the whole-OLS default only
/// for its own subpictures. Distinct grammars never supply one another's
/// inferred delay or DU count.
pub(super) struct Scope {
    pub(super) ols: u16,
    pub(super) part: Option<u16>,
    pub(super) layout: picture::Layout,
    pub(super) max_dus: u64,
}

#[derive(Default)]
struct Evidence {
    output: Option<Target<u32>>,
    whole_count: Option<u32>,
    parts: HashMap<u16, u32>,
    minimum: Option<u32>,
}

impl Evidence {
    fn record(&mut self, part: Option<u16>, count: u32) {
        // D.2.2 has already required identical PT payloads on overlap.
        if let Some(id) = part {
            self.parts.insert(id, count);
        } else {
            self.whole_count = Some(count);
        }
        self.minimum = Some(self.minimum.map_or(count, |old| old.min(count)));
    }

    fn limit(&self, part: Option<u16>) -> Option<u32> {
        match part {
            Some(id) => self.parts.get(&id).copied().or(self.whole_count),
            None => self.minimum,
        }
    }

    fn output(&mut self, part: Option<u16>, delay: u32) -> VvcCodecResult<()> {
        let seen = self
            .output
            .get_or_insert_with(|| Target::Parts(HashMap::new()));
        if !seen.accepts(part.as_slice(), delay) {
            return Err(VvcCodecError::picture(
                "different DUI output delays for one operation point",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    // Content::intern compares all original payload bytes. An exact
    // duplicate in this AU never needs a second reading of the same layout.
    parsed: HashMap<(usize, u8, VvcDecodingUnitLayout), Facts>,
    evidence: HashMap<(u16, picture::Layout), Evidence>,
}

impl Decoder {
    pub(super) fn check(
        &mut self,
        scope: Scope,
        count: Option<u32>,
        pending: &[Pending],
        rbsp: &[u8],
        tid: u8,
    ) -> VvcCodecResult<()> {
        let Some(layout) = scope.layout.decoding_unit else {
            return if pending.is_empty() {
                Ok(())
            } else {
                Err(VvcCodecError::picture(
                    "DUI not enabled by active buffering period",
                ))
            };
        };
        let key = (scope.ols, scope.layout);
        if let Some(count) = count {
            self.evidence
                .entry(key)
                .or_default()
                .record(scope.part, count);
        }
        let mut max = scope.max_dus;
        if let Some(count) = self.evidence.get(&key).and_then(|e| e.limit(scope.part)) {
            max = max.min(u64::from(count));
        }
        for du in pending {
            let n = u64::from(du.prefix.dui_decoding_unit_idx) + 1;
            if n > max {
                return Err(VvcCodecError::picture(
                    "DUI index exceeds decoding unit count",
                ));
            }
            let facts = match self.parsed.entry((du.value, tid, layout)) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => {
                    let start = du.offset as usize;
                    // The range was validated by payload() before interning.
                    let delays = du.prefix.decode_delays(
                        &rbsp[start..start + du.size as usize],
                        layout,
                        tid,
                    )?;
                    *e.insert(Facts {
                        output: delays.dui_dpb_output_du_delay,
                        nonzero: delays
                            .dui_du_cpb_removal_delay_increment
                            .iter()
                            .flatten()
                            .any(|&v| v != 0),
                    })
                }
            };
            // C.1 permits external timing. Even the final visible DUI may
            // be a copy for an earlier DU. Only a tight upper bound proves
            // that no later DU can exist.
            if n == max && facts.nonzero {
                return Err(VvcCodecError::picture(
                    "nonzero removal increment for the last DU",
                ));
            }
            if let Some(delay) = facts.output {
                self.evidence
                    .entry(key)
                    .or_default()
                    .output(scope.part, delay)?;
            }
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
