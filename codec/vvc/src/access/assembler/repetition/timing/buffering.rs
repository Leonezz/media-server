//! H.266 V4 D.3.2. Delay widths cover all BP messages in a CVS. A CPB
//! schedule belongs to an operation point, including its subpicture scope.
//! Annex C.1 permits external timing. Only compare signalled facts.

use super::super::{MAX_AU_TARGETS, Target};
use crate::{
    VvcCodecError, VvcCodecResult,
    access::{VvcGeneralTimingHrd, VvcHrdSublayer, VvcSequenceHeader, VvcVideoParameters},
};
use codec_h26x::{VvcBufferingPeriod, VvcInitialCpb};
use std::{collections::HashMap, sync::Arc};
use wire_codec::WireCodecError;

// §7.4.6.1. Every signalled general_timing_hrd_parameters() in the
// bitstream has the same content. hrd_cpb_cnt_minus1 is encoded once,
// and determines the length of each enabled sublayer schedule list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    nal: bool,
    vcl: bool,
    du: bool,
    schedules: usize,
}

impl Layout {
    fn hrd(general: &VvcGeneralTimingHrd, row: &VvcHrdSublayer) -> Self {
        Self {
            nal: general.general_nal_hrd_params_present_flag,
            vcl: general.general_vcl_hrd_params_present_flag,
            du: general.tick_divisor_minus2.is_some(),
            schedules: row.nal_schedules.len().max(row.vcl_schedules.len()),
        }
    }

    fn bp(bp: &VvcBufferingPeriod) -> Self {
        let first = &bp.sublayers[0][0];
        Self {
            nal: first.bp_nal_initial_cpb_removal_delay.is_some(),
            vcl: first.bp_vcl_initial_cpb_removal_delay.is_some(),
            du: bp.du_hrd.is_some(),
            schedules: bp.sublayers[0].len(),
        }
    }
}

/// Snapshot only BP evidence from this picture's bound sets. An SPS
/// received for the following PU may already replace the same slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::access) struct BpLimits {
    pub(super) max_tid: u8,
    pub(super) single_layer: bool,
    layout: Option<Layout>,
    conflicting: bool,
}

impl BpLimits {
    pub(in crate::access) fn sequence(sps: &VvcSequenceHeader) -> Self {
        Self {
            // §7.4.3.4 infers the VPS bound from the SPS for VPS ID zero.
            max_tid: sps.prefix.sps_max_sublayers_minus1,
            single_layer: true,
            layout: sps
                .timing_hrd
                .as_ref()
                .map(|h| Layout::hrd(&h.general, &h.sublayers[0])),
            conflicting: false,
        }
    }

    pub(super) fn video(vps: &VvcVideoParameters) -> Self {
        Self {
            max_tid: vps.prefix.vps_max_sublayers_minus1,
            single_layer: vps.prefix.vps_max_layers_minus1 == 0,
            layout: vps
                .general_timing_hrd
                .as_ref()
                .map(|g| Layout::hrd(g, &vps.timing_parameters[0].sublayers[0])),
            conflicting: false,
        }
    }

    pub(in crate::access) fn include(&mut self, sps: Self) {
        self.conflicting |= sps.conflicting;
        if let Some(layout) = sps.layout {
            self.conflicting |= *self.layout.get_or_insert(layout) != layout;
        }
    }

    pub(super) fn check(self, bp: &VvcBufferingPeriod) -> VvcCodecResult<()> {
        if bp.bp_max_sublayers_minus1 > self.max_tid {
            return Err(VvcCodecError::picture(
                "buffering period exceeds VPS sublayers",
            ));
        }
        if self.conflicting
            || self
                .layout
                .is_some_and(|expected| Layout::bp(bp) != expected)
        {
            return Err(VvcCodecError::picture(
                "buffering period differs from general HRD parameters",
            ));
        }
        Ok(())
    }
}

fn widths(bp: &VvcBufferingPeriod) -> [u8; 5] {
    // D.3.2 infers the two omitted DU length-minus-one fields as 23.
    const DEFAULT: u8 = 23;
    [
        bp.bp_cpb_initial_removal_delay_length_minus1,
        bp.bp_cpb_removal_delay_length_minus1,
        bp.bp_dpb_output_delay_length_minus1,
        bp.du_hrd.map_or(DEFAULT, |du| {
            du.bp_du_cpb_removal_delay_increment_length_minus1
        }),
        bp.du_hrd
            .map_or(DEFAULT, |du| du.bp_dpb_output_delay_du_length_minus1),
    ]
}

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
enum Pair {
    Nal,
    NalAlt,
    Vcl,
    VclAlt,
}

fn sums(c: VvcInitialCpb) -> impl Iterator<Item = (Pair, u64)> {
    [
        (
            Pair::Nal,
            c.bp_nal_initial_cpb_removal_delay,
            c.bp_nal_initial_cpb_removal_offset,
        ),
        (
            Pair::NalAlt,
            c.bp_nal_initial_alt_cpb_removal_delay,
            c.bp_nal_initial_alt_cpb_removal_offset,
        ),
        (
            Pair::Vcl,
            c.bp_vcl_initial_cpb_removal_delay,
            c.bp_vcl_initial_cpb_removal_offset,
        ),
        (
            Pair::VclAlt,
            c.bp_vcl_initial_alt_cpb_removal_delay,
            c.bp_vcl_initial_alt_cpb_removal_offset,
        ),
    ]
    .into_iter()
    .filter_map(|(kind, delay, offset)| Some((kind, u64::from(delay?) + u64::from(offset?))))
}

#[derive(Clone, Default)]
struct Sums {
    by_schedule: HashMap<(u16, u8, u8, Pair), Target<u64>>,
    retained: usize,
}

impl Sums {
    // Bound retained declarations over the whole CVS independently of
    // the work limit for any one AU. Identical repeats use no new slot.
    fn observe(&mut self, key: (u16, u8, u8, Pair), parts: &[u16], sum: u64) -> VvcCodecResult<()> {
        let full = || {
            VvcCodecError::from(WireCodecError::LengthOverflow {
                value: MAX_AU_TARGETS + 1,
                max: MAX_AU_TARGETS,
            })
        };
        if self.retained == MAX_AU_TARGETS && !self.by_schedule.contains_key(&key) {
            return Err(full());
        }
        let target = self
            .by_schedule
            .entry(key)
            .or_insert_with(|| Target::Parts(HashMap::new()));
        let mut add = |ids: &[u16]| {
            let before = target.len();
            if self.retained == MAX_AU_TARGETS
                && let Target::Parts(parts) = &*target
                && ids.first().is_some_and(|id| !parts.contains_key(id))
            {
                return Err(full());
            }
            if !target.accepts(ids, sum) {
                return Err(VvcCodecError::picture(
                    "initial CPB delay and offset sum changed within a CVS",
                ));
            }
            self.retained = self.retained - before + target.len();
            Ok(())
        };
        if parts.is_empty() {
            add(parts)?;
        } else {
            for id in parts {
                add(std::slice::from_ref(id))?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(in crate::access) struct CvsBuffering {
    widths: Option<[u8; 5]>,
    schedules: Option<Arc<Sums>>,
    pub(super) timing: super::picture::History,
    pub(super) sli: super::subpicture::History,
}

impl CvsBuffering {
    pub(super) fn restart(&mut self) {
        *self = Self {
            sli: std::mem::take(&mut self.sli),
            ..Self::default()
        };
    }

    pub(super) fn observe(
        &mut self,
        bp: &VvcBufferingPeriod,
        ols: u16,
        parts: &[u16],
    ) -> VvcCodecResult<()> {
        let lengths = widths(bp);
        if *self.widths.get_or_insert(lengths) != lengths {
            return Err(VvcCodecError::picture(
                "buffering period delay widths changed within a CVS",
            ));
        }
        let records = Arc::make_mut(self.schedules.get_or_insert_with(Arc::default));
        for (i, row) in bp.sublayers.iter().enumerate() {
            let tid = bp.first_sublayer() + i as u8;
            for (j, &cell) in row.iter().enumerate() {
                for (kind, sum) in sums(cell) {
                    records.observe((ols, tid, j as u8, kind), parts, sum)?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_limit_allows_repeats_and_releases_collapsed_subpictures() {
        let mut sums = Sums::default();
        let ids: Vec<_> = (0..u16::MAX).collect();
        let key = (0, 0, 0, Pair::Nal);
        let other = (0, 0, 0, Pair::Vcl);
        sums.observe(key, &ids, 1).unwrap();
        sums.observe((0, 0, 0, Pair::NalAlt), &[], 2).unwrap();
        assert_eq!(sums.retained, MAX_AU_TARGETS);
        sums.observe(key, &[0], 1).unwrap();
        assert!(sums.observe(key, &[u16::MAX], 1).is_err());
        assert!(sums.observe(other, &[], 3).is_err());
        assert_eq!(sums.by_schedule.len(), 2);
        assert_eq!(sums.by_schedule[&key].len(), ids.len());
        sums.observe(key, &[], 1).unwrap();
        assert_eq!(sums.retained, 2);
        sums.observe(other, &[], 3).unwrap();
    }
}
