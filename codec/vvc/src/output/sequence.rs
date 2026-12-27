//! H.266 V4 §§7.4.2.2, 7.4.3.2, 7.4.3.8, 8.1 and 8.3.1.
use std::collections::HashMap;

use super::{
    references::Mark,
    refresh::{self, Kind, Position, Refresh, Role, Subpicture},
};
use crate::{
    VvcAccessUnit, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNaluType, VvcOpi, VvcSyntax,
    access::{VvcDpbParameters, VvcReferenceGeometry, VvcSequenceHeader},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Boundary {
    Continue,
    EndOfSequence,
    EndOfBitstream,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Limits {
    pub capacity: usize,
    pub reorder: usize,
    pub latency: Option<u64>,
}

impl From<&VvcDpbParameters> for Limits {
    fn from(p: &VvcDpbParameters) -> Self {
        let increase = p.dpb_max_latency_increase_plus1;
        Self {
            capacity: usize::from(p.dpb_max_dec_pic_buffering_minus1) + 1,
            reorder: usize::from(p.dpb_max_num_reorder_pics),
            // Eq. (107). Zero disables this constraint, not all reordering.
            latency: (increase != 0)
                .then(|| u64::from(p.dpb_max_num_reorder_pics) + u64::from(increase) - 1),
        }
    }
}

/// The DPB holds a picture, never independently output subpictures.
#[derive(Clone, Debug)]
pub(super) struct Picture {
    pub role: Role,
    pub tid: u8,
    pub non_ref: bool,
    pub poc: i32,
    pub modulus: i32,
    pub clvss: bool,
    pub output: bool,
    pub limits: Limits,
    pub geometry: VvcReferenceGeometry,
    pub subpictures: Vec<Subpicture>,
}

#[derive(Clone, Debug)]
pub(super) struct Sequence {
    layer: VvcLayerId,
    boundary: Boundary,
    opi: Option<VvcOpi>,
    // Zero denotes an explicitly IRAP-only operation point. Once derived
    // in the first CVS, Htid persists until a new OPI changes it (§8.1.1).
    htid_plus1: u8,
    refresh: Refresh,
    // Allocated only for an SPS with multiple subpictures. Even uniform
    // pictures can follow a mixed picture with different per-index history.
    subpictures: Vec<Refresh>,
    highest: i32,
    previous_tid0: Option<i32>,
    // §7.4.10 setOfPrevPocVals. None means multiple full POCs share this
    // LSB. The key space is bounded by the SPS POC width (at most 16 bits).
    pub recent: HashMap<u16, Option<i32>>,
}

impl Sequence {
    pub fn next<S>(
        state: &mut Option<Self>,
        au: &VvcAccessUnit<S>,
        boundary: Boundary,
    ) -> VvcCodecResult<Picture> {
        let kind = Kind::of(au)?;
        let sps = au.config().sequence();
        let ph = au.picture_header();
        let previous = state.as_ref();
        if sps.sps_inter_layer_prediction_enabled_flag == Some(true)
            || previous.is_some_and(|s| s.layer != au.layer_id())
        {
            return Err(VvcCodecError::unsupported("multi-layer VVC output order"));
        }
        if previous.is_some_and(|s| s.boundary == Boundary::EndOfBitstream) {
            return Err(VvcCodecError::picture("picture after EOB"));
        }
        let clvss = kind.refresh().is_some_and(VvcNaluType::is_idr)
            || previous.is_none_or(|s| s.boundary == Boundary::EndOfSequence);
        let modulus = 1i32
            << (sps
                .prefix
                .sample_format
                .expect("bound SPS")
                .sps_log2_max_pic_order_cnt_lsb_minus4
                + 4);
        let poc = derive_poc(
            ph.ph_pic_order_cnt_lsb,
            ph.ph_poc_msb_cycle_val,
            modulus,
            clvss,
            previous.and_then(|s| s.previous_tid0),
        )?;
        let pos = Position {
            poc,
            previous_max: previous.map_or(poc, |s| s.highest),
            recovery_count: ph.ph_recovery_poc_cnt,
            clvss,
            fields: sps.sps_field_seq_flag,
        };
        let layout = sps.subpictures.as_ref().filter(|l| l.regions.len() > 1);
        let opi = au.units().iter().find_map(|(nal, _)| match nal.syntax() {
            VvcSyntax::Opi(opi) => Some(*opi),
            _ => None,
        });
        if opi.is_some_and(|o| o.opi_ols_idx.is_some_and(|ols| ols != 0)) {
            return Err(VvcCodecError::unsupported("unknown VVC output layer set"));
        }
        if opi.is_some_and(|o| {
            o.opi_ols_idx.is_none() && o.opi_htid_plus1.is_none() && !o.opi_extension_flag
        }) {
            return Err(VvcCodecError::picture("empty operating point information"));
        }
        if clvss {
            let initial = kind
                .refresh()
                .ok_or_else(|| VvcCodecError::picture("missing initial IRAP or GDR picture"))?;
            let refresh = Refresh::new(initial, &pos);
            let htid_plus1 = opi
                .and_then(|o| o.opi_htid_plus1)
                .or_else(|| previous.map(|s| s.htid_plus1))
                .unwrap_or_else(|| {
                    let max = match au.config().vps().map(|nal| nal.syntax()) {
                        Some(VvcSyntax::Vps(vps)) => vps.vps_max_sublayers_minus1,
                        _ => sps.prefix.sps_max_sublayers_minus1,
                    };
                    max + 1
                });
            *state = Some(Self {
                layer: au.layer_id(),
                boundary,
                opi,
                htid_plus1,
                subpictures: vec![refresh.clone(); layout.map_or(0, |l| l.regions.len())],
                refresh,
                highest: poc,
                previous_tid0: None,
                recent: HashMap::new(),
            });
        }
        let sequence = state.as_mut().expect("CLVSS initialized the sequence");
        if !clvss {
            if let Some(opi) = opi {
                if kind.refresh().is_none()
                    || sequence.opi.is_some_and(|old| old != opi)
                    || opi.opi_htid_plus1.is_some_and(|n| n != sequence.htid_plus1)
                {
                    return Err(VvcCodecError::picture("operating point changed inside CVS"));
                }
                sequence.opi = Some(opi);
            }
            sequence.boundary = boundary;
        }
        if sequence.htid_plus1 == 0
            && !(kind.refresh().is_some_and(VvcNaluType::is_irap)
                || ph.ph_recovery_poc_cnt == Some(0))
        {
            return Err(VvcCodecError::picture(
                "non-refresh picture at an IRAP-only operating point",
            ));
        }
        let role = sequence.refresh.classify(kind, &pos)?;
        let mut subpictures = Vec::with_capacity(sequence.subpictures.len());
        if let Some(layout) = layout {
            let mut groups = refresh::groups(au.slices());
            for (region, refresh) in layout.regions.iter().zip(&mut sequence.subpictures) {
                let first = groups
                    .next()
                    .ok_or_else(|| VvcCodecError::picture("missing subpicture"))?;
                let first = &first[0];
                subpictures.push(Subpicture {
                    id: first
                        .sh_subpic_id
                        .ok_or_else(|| VvcCodecError::picture("missing subpicture ID"))?,
                    treated_as_picture: region.sps_subpic_treated_as_pic_flag.unwrap_or(true),
                    role: refresh.classify(Kind::Uniform(first.nal_unit_type), &pos)?,
                });
            }
            if groups.next().is_some() || subpictures.len() != layout.regions.len() {
                return Err(VvcCodecError::picture("inconsistent subpicture layout"));
            }
        }
        Ok(Picture {
            role,
            tid: au.temporal_id(),
            non_ref: ph.prefix.ph_non_ref_pic_flag,
            poc,
            modulus,
            clvss,
            output: ph.ph_pic_output_flag.unwrap_or(true) && !role.recovery.hidden(),
            limits: limits(sps, sequence.htid_plus1, au.temporal_id())?,
            geometry: au.config().reference_geometry(),
            subpictures,
        })
    }

    pub fn commit(&mut self, picture: &Picture, references: &[Mark]) -> VvcCodecResult<()> {
        let poc = picture.poc;
        // C.4 item 8 also constrains timing-HRD pictures. Check the subset
        // available here, independently of clocks or a decoder's queue.
        if !picture.clvss {
            let mut low = poc;
            let mut high = poc;
            for other in self
                .previous_tid0
                .into_iter()
                .chain(references.iter().filter(|r| !r.long_term).map(|r| r.poc))
            {
                low = low.min(other);
                high = high.max(other);
            }
            if high.abs_diff(low) >= (picture.modulus / 2) as u32 {
                return Err(VvcCodecError::picture(
                    "POC interval outside half the LSB range",
                ));
            }
        }
        let lsb = |value: i32| value.rem_euclid(picture.modulus) as u16;
        if self.previous_tid0 == Some(poc) || self.recent.get(&lsb(poc)) == Some(&Some(poc)) {
            return Err(VvcCodecError::picture("duplicate picture order count"));
        }
        if picture.tid == 0 && !picture.non_ref && !picture.role.kind.leading() {
            self.previous_tid0 = Some(poc);
            self.recent.clear();
            for r in references {
                self.remember(lsb(r.poc), r.poc);
            }
        }
        self.remember(lsb(poc), poc);
        self.highest = self.highest.max(poc);
        Ok(())
    }

    fn remember(&mut self, lsb: u16, poc: i32) {
        let previous = self.recent.entry(lsb).or_insert(Some(poc));
        if *previous != Some(poc) {
            *previous = None;
        }
    }
}

// In a single-layer OLS the SPS supplies dpb_parameters (Annex C.1).
// The effective Htid is for the operation point, not the current picture.
fn limits(sps: &VvcSequenceHeader, htid_plus1: u8, tid: u8) -> VvcCodecResult<Limits> {
    let max = sps.prefix.sps_max_sublayers_minus1;
    let htid = htid_plus1.saturating_sub(1);
    if tid > htid {
        return Err(VvcCodecError::picture(
            "picture exceeds operating point temporal limit",
        ));
    }
    let index = if sps.sps_sublayer_dpb_params_flag == Some(true) {
        usize::from(htid.min(max))
    } else {
        0
    };
    sps.dpb_parameters
        .get(index)
        .map(Limits::from)
        .ok_or_else(|| VvcCodecError::picture("missing DPB parameters"))
}

// §§8.3.1, Eqs. (205)–(206). Use wide signed values through both the
// negative wrap and the explicit-cycle product; only the final POC is i32.
pub(super) fn derive_poc(
    lsb: u16,
    cycle: Option<u32>,
    modulus: i32,
    clvss: bool,
    previous_tid0: Option<i32>,
) -> VvcCodecResult<i32> {
    let low = i64::from(lsb);
    let modulus = i64::from(modulus);
    let msb = if let Some(cycle) = cycle {
        i64::from(cycle) * modulus
    } else if clvss {
        0
    } else {
        let previous =
            i64::from(previous_tid0.ok_or_else(|| VvcCodecError::picture("missing prevTid0Pic"))?);
        let prev_low = previous.rem_euclid(modulus);
        let prev_high = previous - prev_low;
        if prev_low - low >= modulus / 2 {
            prev_high + modulus
        } else if low - prev_low > modulus / 2 {
            prev_high - modulus
        } else {
            prev_high
        }
    };
    i32::try_from(msb + low).map_err(|_| VvcCodecError::picture("picture order count overflow"))
}
