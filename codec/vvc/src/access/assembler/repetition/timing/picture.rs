//! H.266 D.4 and D.5. A BP selects syntax only in its own OLS. Unlike
//! the D.2.2 payload agreement class this is an actual operation point.

use super::super::{Content, MAX_AU_TARGETS};
use crate::{VvcCodecError, VvcCodecResult, VvcNalUnit, access::VvcAccessUnitAssembler};
use codec_h26x::{
    VvcBufferingPeriod, VvcDecodingUnitLayout, VvcPictureTiming, VvcPictureTimingLayout,
    VvcPictureTimingPayload, VvcPtSublayer,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use wire_codec::WireCodecError;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct Layout {
    pub(super) nal_hrd: bool,
    pub(super) picture: VvcPictureTimingLayout,
    pub(super) decoding_unit: Option<VvcDecodingUnitLayout>,
}

impl TryFrom<&VvcBufferingPeriod> for Layout {
    type Error = WireCodecError;
    fn try_from(bp: &VvcBufferingPeriod) -> Result<Self, Self::Error> {
        Ok(Self {
            nal_hrd: bp.nal_hrd_params_present(),
            picture: VvcPictureTimingLayout::try_from(bp)?,
            decoding_unit: VvcDecodingUnitLayout::from_buffering_period(bp)?,
        })
    }
}

#[derive(Clone, Default)]
struct Selection {
    // A full BP replaces all earlier local layouts. Local declarations
    // replace just their listed subpictures, including a local invalidation.
    whole: Option<Layout>,
    parts: BTreeMap<u16, Option<Layout>>,
}

impl Selection {
    fn len(&self) -> usize {
        usize::from(self.whole.is_some()) + self.parts.len()
    }
}

#[derive(Clone, Default)]
struct Layouts {
    targets: HashMap<u16, Selection>,
    retained: usize,
}

#[derive(Clone, Default)]
pub(super) struct History(Option<Arc<Layouts>>);

impl History {
    // D.4.2. A decoded BP always enables NAL or VCL HRD. A partial
    // replacement or an unknown BP cannot prove a whole-AU obligation.
    pub(super) fn covers_whole(&self, id: u16) -> bool {
        self.0
            .as_ref()
            .and_then(|s| s.targets.get(&id))
            .is_some_and(|p| p.whole.is_some() && p.parts.is_empty())
    }

    pub(super) fn set(
        &mut self,
        id: u16,
        parts: &[u16],
        layout: Option<Layout>,
    ) -> VvcCodecResult<()> {
        if layout.is_none()
            && self
                .0
                .as_ref()
                .is_none_or(|state| !state.targets.contains_key(&id))
        {
            return Ok(());
        }
        let state = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
        if state.retained == MAX_AU_TARGETS && !state.targets.contains_key(&id) {
            return Err(capacity());
        }
        let sel = state.targets.entry(id).or_default();
        if parts.is_empty() {
            state.retained -= sel.len();
            sel.parts.clear();
            sel.whole = layout;
            state.retained += sel.len();
        } else {
            for &part in parts {
                if layout == sel.whole {
                    state.retained -= usize::from(sel.parts.remove(&part).is_some());
                } else {
                    if state.retained == MAX_AU_TARGETS && !sel.parts.contains_key(&part) {
                        return Err(capacity());
                    }
                    state.retained += usize::from(sel.parts.insert(part, layout).is_none());
                }
            }
        }
        if sel.len() == 0 {
            state.targets.remove(&id);
        }
        Ok(())
    }

    pub(super) fn visit(
        &self,
        id: u16,
        parts: &[u16],
        content: &mut Content,
        messages: usize,
        mut check: impl FnMut(Option<u16>, Option<Layout>) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<()> {
        let Some(sel) = self.0.as_ref().and_then(|state| state.targets.get(&id)) else {
            // Annex C.1 permits the timing inputs to be provided externally.
            return check(None, None);
        };
        if parts.is_empty() {
            // The direct targets were already charged. Also bound the
            // Cartesian product with active local BP overrides.
            content.charge(sel.parts.len().saturating_mul(messages))?;
            check(None, sel.whole)?;
            for (&part, &layout) in &sel.parts {
                check(Some(part), layout)?;
            }
        } else {
            for part in parts {
                check(
                    Some(*part),
                    sel.parts.get(part).copied().unwrap_or(sel.whole),
                )?;
            }
        }
        Ok(())
    }
}

fn capacity() -> VvcCodecError {
    WireCodecError::LengthOverflow {
        value: MAX_AU_TARGETS + 1,
        max: MAX_AU_TARGETS,
    }
    .into()
}

#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub(super) ctbs: u64,
    pub(super) max_dus: u64,
    pub(super) field_seq: bool,
    pub(super) zero_dpb: bool,
    pub(super) all_rasl: bool,
}

pub(super) struct Facts {
    pub(super) lower: Vec<Option<VvcPtSublayer>>,
    required_ctbs: u64,
    pub(super) count: Option<u32>,
    pub(super) removal_minus1: u32,
    pub(super) output_delay: u32,
    pub(super) periods_minus1: u8,
    alternatives: bool,
}

impl From<VvcPictureTiming> for Facts {
    fn from(pt: VvcPictureTiming) -> Self {
        let mut required_ctbs = 1;
        if let Some(du) = &pt.du_cpb {
            required_ctbs = required_ctbs.max(du.units.len() as u64);
            for unit in &du.units {
                required_ctbs = required_ctbs.max(u64::from(unit.pt_num_nalus_in_du_minus1) + 1);
            }
        }
        Self {
            required_ctbs,
            lower: pt.sublayers,
            count: pt.du_cpb.as_ref().map(|du| du.units.len().max(1) as u32),
            removal_minus1: pt.pt_cpb_removal_delay_minus1,
            output_delay: pt.pt_dpb_output_delay,
            periods_minus1: pt.pt_display_elemental_periods_minus1,
            alternatives: !pt.alternatives.is_empty(),
        }
    }
}

impl Facts {
    fn check(&self, limits: Limits) -> VvcCodecResult<()> {
        if self.required_ctbs > limits.ctbs {
            return Err(VvcCodecError::picture(
                "PT decoding unit or NAL count exceeds PicSizeInCtbsY",
            ));
        }
        if self
            .count
            .is_some_and(|count| u64::from(count) > limits.max_dus)
        {
            return Err(VvcCodecError::picture(
                "PT has more decoding units than VCL NALs",
            ));
        }
        if self.alternatives && limits.all_rasl {
            return Err(VvcCodecError::picture("alternative PT timing on a RASL AU"));
        }
        if self.output_delay != 0 && limits.zero_dpb {
            return Err(VvcCodecError::picture(
                "nonzero PT output delay with one DPB slot",
            ));
        }
        if self.periods_minus1 != 0 && limits.field_seq {
            return Err(VvcCodecError::picture(
                "multiple PT display periods in a field sequence",
            ));
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Decoder {
    // Content::intern has already checked byte equality, including EPBs
    // removed for comparison. Never repeat a large decode per OLS or DU.
    parsed: HashMap<(usize, u8, VvcPictureTimingLayout), Facts>,
    bytes: usize,
}

impl Decoder {
    pub(super) fn check(
        &mut self,
        nal: &VvcNalUnit,
        payload: VvcPictureTimingPayload,
        value: usize,
        layout: VvcPictureTimingLayout,
        limits: Limits,
    ) -> VvcCodecResult<&Facts> {
        use std::collections::hash_map::Entry;
        let tid = nal.header().temporal_id();
        let facts = match self.parsed.entry((value, tid, layout)) {
            Entry::Occupied(o) => o.into_mut(),
            Entry::Vacant(v) => {
                // Even a common PT with different BP layouts must fit a
                // single AU's worth of input across all distinct readings.
                let max = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
                self.bytes = self.bytes.saturating_add(payload.size() as usize);
                if self.bytes > max {
                    return Err(WireCodecError::LengthOverflow {
                        value: self.bytes,
                        max,
                    }
                    .into());
                }
                let pt = payload.decode(nal.payload(), layout, tid)?;
                v.insert(Facts::from(pt))
            }
        };
        facts.check(limits)?;
        Ok(facts)
    }
}
