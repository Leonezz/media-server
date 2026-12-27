//! H.266 V4 §§7.4.10–11 and 8.3.2. Resolve each slice against the same
//! pre-picture DPB. List positions and repeated references must survive.
use std::collections::HashMap;

use super::{
    dpb::Dpb,
    sequence::{Input, Picture},
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId,
    access::{
        VvcDirectReference, VvcRefPicList, VvcReferenceScale, VvcReferenceSelection, VvcSliceHeader,
    },
};

/// Signalled reference identity. An LSB-only target does not assert an MSB.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VvcReferenceTarget {
    ShortTerm(i32),
    LongTerm(i32),
    LongTermLsb(u16),
    /// Exact lower-layer PU in this AU. The VPS direct-reference index
    /// belongs to the RPL syntax and is not a layer ID.
    InterLayer {
        layer_id: VvcLayerId,
        poc: i32,
    },
}

impl VvcReferenceTarget {
    pub(super) fn long_term(self) -> bool {
        matches!(self, Self::LongTerm(_) | Self::LongTermLsb(_))
    }

    pub(super) fn matches(self, poc: i32, modulus: i32) -> bool {
        match self {
            Self::ShortTerm(p) | Self::LongTerm(p) => p == poc,
            Self::LongTermLsb(lsb) => i32::from(lsb) == poc.rem_euclid(modulus),
            Self::InterLayer { .. } => false,
        }
    }

    // §8.3.4: RefPicLtPocList carries only the low bits when no MSB
    // cycle was signalled. It cannot acquire an earlier picture's identity.
    pub(super) fn generated_poc(self) -> VvcCodecResult<i32> {
        match self {
            Self::ShortTerm(p) | Self::LongTerm(p) => Ok(p),
            Self::LongTermLsb(lsb) => Ok(i32::from(lsb)),
            Self::InterLayer { .. } => Err(VvcCodecError::picture("missing inter-layer reference")),
        }
    }
}

/// Where this list entry points after reference list construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcReferenceSource<T> {
    Picture {
        id: T,
        poc: i32,
    },
    /// Unavailable reference generated at a CLVSS, with no coded bytes.
    Generated {
        poc: i32,
    },
    /// Absent inactive entry, ignored for reference marking.
    Missing,
}

impl<T: Copy> VvcReferenceSource<T> {
    pub fn id(self) -> Option<T> {
        match self {
            Self::Picture { id, .. } => Some(id),
            Self::Generated { .. } | Self::Missing => None,
        }
    }

    pub fn poc(self) -> Option<i32> {
        match self {
            Self::Picture { poc, .. } | Self::Generated { poc } => Some(poc),
            Self::Missing => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcReferenceBinding<T> {
    pub target: VvcReferenceTarget,
    pub source: VvcReferenceSource<T>,
    /// Scaling ratios from the referenced picture's own geometry. An absent
    /// inactive slot has no associated geometry.
    pub scale: Option<VvcReferenceScale>,
    /// Eligible for inter prediction in this slice, not proof of block usage.
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcSliceReferences<T> {
    /// List 0 and list 1, each including inactive entries in signalled order.
    pub lists: [Vec<VvcReferenceBinding<T>>; 2],
    /// The resolved ColPic when temporal motion vector prediction is enabled.
    pub collocated: Option<VvcReferenceSource<T>>,
}

/// One reference in setOfRefPics, independent of list order and multiplicity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Mark {
    pub poc: i32,
    pub long_term: bool,
}

impl<T: Copy> VvcSliceReferences<T> {
    pub(super) fn marking(&self) -> VvcCodecResult<Vec<Mark>> {
        let mut selected = Vec::new();
        for binding in self.lists.iter().flatten() {
            // §8.3.2 setOfRefPics contains only same-layer references.
            // ILRPs may legitimately differ between slices.
            if matches!(binding.target, VvcReferenceTarget::InterLayer { .. }) {
                continue;
            }
            let Some(poc) = binding.source.poc() else {
                continue;
            };
            let long_term = binding.target.long_term();
            match selected.binary_search_by_key(&poc, |r: &Mark| r.poc) {
                Ok(i) if selected[i].long_term != long_term => {
                    return Err(VvcCodecError::picture("picture used as both STRP and LTRP"));
                }
                Ok(_) => {}
                Err(i) => selected.insert(i, Mark { poc, long_term }),
            }
        }
        Ok(selected)
    }
}

pub(super) fn resolve<T: Copy>(
    input: &Input<'_>,
    slice: &VvcSliceHeader,
    picture: &Picture,
    index: usize,
    recent: &HashMap<u16, Option<i32>>,
    dpb: &mut Dpb<T>,
    direct: &impl Fn(u8) -> Option<VvcDirectReference>,
) -> VvcCodecResult<VvcSliceReferences<T>> {
    let ph = input.ph;
    let sps = input.config.sequence();
    let mut lists = [Vec::new(), Vec::new()];
    let treated = picture
        .subpictures
        .get(index)
        .is_some_and(|p| p.region.treated_as_picture);
    let mut whole_layer = None;
    let counts = slice.active_counts();
    let collocated = slice.collocated_reference(ph);
    let selections = slice.reference_lists(ph);
    if selections.is_empty() && slice.nal_unit_type.is_idr() && counts == [0, 0] {
        return Ok(VvcSliceReferences {
            lists,
            collocated: None,
        });
    }
    if selections.len() != lists.len() {
        return Err(VvcCodecError::picture("incomplete reference list pair"));
    }
    for (i, selection) in selections.iter().enumerate() {
        let list = selection
            .selected(sps, i)
            .ok_or_else(|| VvcCodecError::picture("missing selected reference list"))?;
        let active = usize::from(counts[i]);
        if list.entries.len() < active {
            return Err(VvcCodecError::picture(
                "active reference count exceeds list",
            ));
        }
        let weighted = sps.sps_weighted_pred_flag || sps.sps_weighted_bipred_flag;
        lists[i].reserve(list.entries.len());
        targets(list, selection, picture, weighted, |request| {
            let active = lists[i].len() < active;
            let is_collocated = collocated == Some((i, lists[i].len()));
            let (binding, whole) = match request {
                Request::SameLayer(target) => {
                    if let VvcReferenceTarget::LongTermLsb(lsb) = target
                        && recent.get(&lsb).is_some_and(Option::is_none)
                    {
                        return Err(VvcCodecError::picture(
                            "ambiguous long-term POC LSB history",
                        ));
                    }
                    (
                        dpb.resolve(picture, index, target, active, is_collocated)?,
                        false,
                    )
                }
                Request::Direct(layer_index) => {
                    let layer = direct(layer_index).ok_or_else(|| {
                        VvcCodecError::picture("missing direct reference layer in this AU")
                    })?;
                    dpb.resolve_inter_layer(picture, index, layer, active, is_collocated)?
                }
            };
            // §8.3.2. A treated subpicture can use matching regions or
            // only whole-picture ILRPs, never a mixture of the two.
            if active && treated && whole_layer.replace(whole).is_some_and(|old| old != whole) {
                return Err(VvcCodecError::picture(
                    "mixed whole-layer and subpicture references",
                ));
            }
            lists[i].push(binding);
            Ok(())
        })?;
    }
    let collocated = collocated
        .map(|(list, index)| {
            lists[list]
                .get(index)
                .filter(|r| r.active)
                .map(|r| r.source)
                .ok_or_else(|| VvcCodecError::picture("missing collocated reference"))
        })
        .transpose()?;
    Ok(VvcSliceReferences { lists, collocated })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Request {
    SameLayer(VvcReferenceTarget),
    Direct(u8),
}

// Eqs. (147)–(151), (209). The short-term base advances only at STRP
// entries; the cumulative cycle delta advances only at LTRP entries.
pub(super) fn targets(
    list: &VvcRefPicList,
    selection: &VvcReferenceSelection,
    picture: &Picture,
    weighted: bool,
    mut emit: impl FnMut(Request) -> VvcCodecResult<()>,
) -> VvcCodecResult<()> {
    let mut base = picture.poc;
    let mut cycles = 0i64;
    let mut long_term = 0;
    let modulus = i64::from(picture.modulus);
    let msb = i64::from(picture.poc) - i64::from(picture.poc).rem_euclid(modulus);
    for (i, entry) in list.entries.iter().enumerate() {
        if let Some(index) = entry.ilrp_idx {
            emit(Request::Direct(index))?;
        } else if entry.st_ref_pic_flag.unwrap_or(true) {
            let coded = entry
                .abs_delta_poc_st
                .ok_or_else(|| VvcCodecError::picture("missing short-term POC delta"))?;
            let magnitude = i64::from(coded) + i64::from(i == 0 || !weighted);
            let delta = if entry.strp_entry_sign_flag.unwrap_or(false) {
                -magnitude
            } else {
                magnitude
            };
            base = i32::try_from(i64::from(base) + delta)
                .map_err(|_| VvcCodecError::picture("short-term POC overflow"))?;
            emit(Request::SameLayer(VvcReferenceTarget::ShortTerm(base)))?;
        } else {
            let lsb = entry
                .rpls_poc_lsb_lt
                .or_else(|| selection.poc_lsb_lt.get(long_term).copied())
                .ok_or_else(|| VvcCodecError::picture("missing long-term POC LSB"))?;
            let delta = selection
                .delta_poc_msb_cycle_lt
                .get(long_term)
                .ok_or_else(|| VvcCodecError::picture("missing long-term cycle presence"))?;
            long_term += 1;
            let target = if let Some(delta) = *delta {
                // The syntax reader has already bounded the per-entry delta.
                // The cumulative product can still exceed the POC domain.
                cycles += i64::from(delta);
                let full = i32::try_from(msb - cycles * modulus + i64::from(lsb))
                    .map_err(|_| VvcCodecError::picture("long-term POC overflow"))?;
                VvcReferenceTarget::LongTerm(full)
            } else {
                VvcReferenceTarget::LongTermLsb(lsb)
            };
            emit(Request::SameLayer(target))?;
        }
    }
    Ok(())
}
