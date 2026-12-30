//! H.266 V4 §§7.4.2.2, 7.4.3.2, 7.4.3.8, 8.1 and 8.3.1.
use std::collections::{BTreeMap, HashMap};

use super::{
    references::Mark,
    refresh::{Kind, Position, RecoveryPoints, Refresh, Region, Role, Subpicture},
};
use crate::{
    VvcAccessUnit, VvcCodecError, VvcCodecResult, VvcConfig, VvcLayerId, VvcNalUnit, VvcNaluType,
    access::{
        RapBinding, VvcDpbParameters, VvcPictureHeader, VvcReferenceGeometry, VvcSequenceHeader,
        VvcSliceHeader, subpicture_groups,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Boundary {
    Continue,
    EndOfSequence,
    EndOfBitstream,
}

impl Boundary {
    pub fn of<S>(units: &[(VvcNalUnit, S)]) -> Self {
        match units.last().map(|(n, _)| n.header().nal_unit_type) {
            Some(VvcNaluType::EosNut) => Self::EndOfSequence,
            Some(VvcNaluType::EobNut) => Self::EndOfBitstream,
            _ => Self::Continue,
        }
    }
}

/// A single-layer AU uses the SPS and its own prevTid0Pic. For a selected
/// multi-layer OLS the assembler has already resolved §8.3.1 while grouping
/// the retained PUs. Re-deriving POC from the current layer would be wrong
/// when the current AU contains a picture of a reference layer.
#[derive(Clone, Copy)]
pub(super) enum Order {
    Single {
        htid_plus1: u8,
    },
    Layered {
        poc: i32,
        clvss: bool,
        output_layer: bool,
        first_in_cvs: bool,
        limits: Limits,
    },
}

pub(super) struct Input<'a> {
    pub signals: crate::access::OutputSignals<'a>,
    pub layer: VvcLayerId,
    pub constrained_rasl: bool,
    pub field: Option<(usize, codec_h26x::VvcFieldInfo)>,
    pub raps: &'a [RapBinding],
    pub other_edraps: usize,
    pub tid: u8,
    pub config: &'a VvcConfig,
    pub ph: &'a VvcPictureHeader,
    pub slices: &'a [VvcSliceHeader],
    pub boundary: Boundary,
    pub order: Order,
}

impl<'a> Input<'a> {
    pub fn single<S>(au: &'a VvcAccessUnit<S>) -> Self {
        Self {
            signals: au.output_signals(),
            layer: au.layer_id(),
            constrained_rasl: au.coded_picture().constrained_rasl(),
            field: au.coded_picture().field(),
            raps: au.coded_picture().dependent_raps(),
            other_edraps: 0,
            tid: au.temporal_id(),
            config: au.config(),
            ph: au.picture_header(),
            slices: au.slices(),
            boundary: Boundary::of(au.units()),
            order: Order::Single {
                htid_plus1: au.operating_point().htid_plus1(),
            },
        }
    }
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
    pub constrained_rasl: bool,
    pub field: super::fields::Signal,
    pub layer: VvcLayerId,
    pub tid: u8,
    pub non_ref: bool,
    pub gdr_recovery_zero: bool,
    pub poc: i32,
    pub modulus: i32,
    pub clvss: bool,
    pub output: bool,
    pub limits: Limits,
    pub geometry: VvcReferenceGeometry,
    pub subpictures: Vec<Subpicture>,
}

/// §8.3.1 applies to every coded picture in this layer of the CVS, even
/// after bumping or unmarking it. Store disjoint, inclusive runs so normal
/// reordering and long contiguous sequences do not need a slot per picture.
#[derive(Clone, Debug, Default)]
struct CodedPocs {
    ranges: BTreeMap<i32, i32>,
}

impl CodedPocs {
    // Local tracking budget for sparse streams. Never evict a range and
    // silently accept a duplicate if an input exceeds this limit.
    const MAX_RANGES: usize = 1 << 16;

    fn highest(&self) -> Option<i32> {
        self.ranges.last_key_value().map(|(_, &end)| end)
    }

    fn insert(&mut self, poc: i32) -> VvcCodecResult<()> {
        let start = match self.ranges.range(..=poc).next_back() {
            Some((_, &end)) if end >= poc => {
                return Err(VvcCodecError::picture("duplicate picture order count"));
            }
            Some((&start, &end)) if end.checked_add(1) == Some(poc) => start,
            _ => poc,
        };
        let end = poc
            .checked_add(1)
            .and_then(|next| self.ranges.remove(&next))
            .unwrap_or(poc);
        if start == poc && end == poc && self.ranges.len() >= Self::MAX_RANGES {
            return Err(VvcCodecError::unsupported(
                "CVS picture order count range budget",
            ));
        }
        self.ranges.insert(start, end);
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Sequence {
    layer: VvcLayerId,
    boundary: Boundary,
    refresh: Refresh,
    pub edraps: super::drap::History,
    recovery_points: RecoveryPoints,
    // Allocated only for an SPS with multiple subpictures. Even uniform
    // pictures can follow a mixed picture with different per-index history.
    subpictures: Vec<Refresh>,
    coded: CodedPocs,
    previous_tid0: Option<i32>,
    // §7.4.10 setOfPrevPocVals. None means multiple full POCs share this
    // LSB. The key space is bounded by the SPS POC width (at most 16 bits).
    pub recent: HashMap<u16, Option<i32>>,
}

impl Sequence {
    pub fn previous_irap(&self, region: Option<usize>) -> Option<i32> {
        match region {
            None => self.refresh.previous_irap(),
            Some(i) => self.subpictures.get(i)?.previous_irap(),
        }
    }

    pub fn associated_irap(&self) -> Option<i32> {
        self.refresh.associated_irap()
    }

    pub fn next(state: &mut Option<Self>, input: &Input<'_>) -> VvcCodecResult<Picture> {
        let kind = Kind::of(input)?;
        let sps = input.config.sequence();
        let ph = input.ph;
        let previous = state.as_ref();
        if (matches!(input.order, Order::Single { .. })
            && sps.sps_inter_layer_prediction_enabled_flag == Some(true))
            || previous.is_some_and(|s| s.layer != input.layer)
        {
            return Err(VvcCodecError::unsupported("multi-layer VVC output order"));
        }
        if previous.is_some_and(|s| s.boundary == Boundary::EndOfBitstream) {
            return Err(VvcCodecError::picture("picture after EOB"));
        }
        let modulus = input.config.poc_modulus();
        let (poc, clvss, output_layer, limits) = match input.order {
            Order::Single { htid_plus1 } => {
                let clvss = kind.refresh().is_some_and(VvcNaluType::is_idr)
                    || previous.is_none_or(|s| s.boundary == Boundary::EndOfSequence);
                let poc = derive_poc(
                    ph.ph_pic_order_cnt_lsb,
                    ph.ph_poc_msb_cycle_val,
                    modulus,
                    clvss,
                    previous.and_then(|s| s.previous_tid0),
                )?;
                if clvss {
                    *state = None;
                }
                (poc, clvss, true, limits(sps, htid_plus1)?)
            }
            Order::Layered {
                poc,
                clvss,
                output_layer,
                limits,
                ..
            } => (poc, clvss, output_layer, limits),
        };
        let pos = Position {
            poc,
            previous_max: state.as_ref().and_then(|s| s.coded.highest()),
            recovery_count: ph.ph_recovery_poc_cnt,
            clvss,
            fields: sps.sps_field_seq_flag,
        };
        let layout = sps.subpictures.as_ref().filter(|l| l.regions.len() > 1);
        if clvss {
            let initial = kind
                .refresh()
                .ok_or_else(|| VvcCodecError::picture("missing initial IRAP or GDR picture"))?;
            let prior = state.take();
            let refresh = Refresh::start(initial, &pos, prior.as_ref().map(|s| &s.refresh))?;
            let subpictures = (0..layout.map_or(0, |l| l.regions.len()))
                .map(|index| {
                    Refresh::start(
                        initial,
                        &pos,
                        prior.as_ref().and_then(|s| s.subpictures.get(index)),
                    )
                })
                .collect::<VvcCodecResult<_>>()?;
            *state = Some(Self {
                layer: input.layer,
                boundary: input.boundary,
                subpictures,
                refresh,
                edraps: Default::default(),
                recovery_points: RecoveryPoints::default(),
                // A layer can restart inside one CVS. §8.3.1 uniqueness
                // still covers its coded pictures before that CLVSS.
                coded: prior.map_or_else(CodedPocs::default, |s| s.coded),
                previous_tid0: None,
                recent: HashMap::new(),
            });
        }
        let sequence = state
            .as_mut()
            .ok_or_else(|| VvcCodecError::picture("missing VVC layer start"))?;
        sequence.boundary = input.boundary;
        sequence.recovery_points.observe(&pos)?;
        let role = sequence.refresh.classify(kind, &pos)?;
        let mut subpictures = Vec::with_capacity(sequence.subpictures.len());
        if let Some(layout) = layout {
            let mut groups = subpicture_groups(input.slices);
            for (region, refresh) in layout.regions.iter().zip(&mut sequence.subpictures) {
                let first = groups
                    .next()
                    .ok_or_else(|| VvcCodecError::picture("missing subpicture"))?;
                let first = &first[0];
                subpictures.push(Subpicture {
                    region: Region {
                        id: first
                            .sh_subpic_id
                            .ok_or_else(|| VvcCodecError::picture("missing subpicture ID"))?,
                        treated_as_picture: region.sps_subpic_treated_as_pic_flag.unwrap_or(true),
                        ctu_log2: sps.prefix.sps_log2_ctu_size_minus5 + 5,
                        extent: [
                            region.sps_subpic_ctu_top_left_x,
                            region.sps_subpic_ctu_top_left_y,
                            region.sps_subpic_width_minus1,
                            region.sps_subpic_height_minus1,
                        ],
                    },
                    role: refresh.classify(Kind::Uniform(first.nal_unit_type), &pos)?,
                });
            }
            if groups.next().is_some() || subpictures.len() != layout.regions.len() {
                return Err(VvcCodecError::picture("inconsistent subpicture layout"));
            }
        }
        Ok(Picture {
            role,
            constrained_rasl: input.constrained_rasl,
            field: super::fields::Signal::new(sps.sps_field_seq_flag, input.field),
            layer: input.layer,
            tid: input.tid,
            non_ref: ph.prefix.ph_non_ref_pic_flag,
            gdr_recovery_zero: kind == Kind::Uniform(VvcNaluType::GdrNut)
                && ph.ph_recovery_poc_cnt == Some(0),
            poc,
            modulus,
            clvss,
            output: output_layer
                && ph.ph_pic_output_flag.unwrap_or(true)
                && !role.recovery.hidden(),
            limits,
            geometry: input.config.reference_geometry(),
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
        self.coded.insert(poc)?;
        let lsb = |value: i32| value.rem_euclid(picture.modulus) as u16;
        if picture.tid == 0 && !picture.non_ref && !picture.role.kind.leading() {
            self.previous_tid0 = Some(poc);
            self.recent.clear();
            for r in references {
                self.remember(lsb(r.poc), r.poc);
            }
        }
        self.remember(lsb(poc), poc);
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
// The assembler already applied §8.1.1, including inherited declarations,
// external choices and the stronger restrictions of opi_htid_plus1 == 0.
fn limits(sps: &VvcSequenceHeader, htid_plus1: u8) -> VvcCodecResult<Limits> {
    sps.dpb_for_tid(htid_plus1.saturating_sub(1))
        .map(Limits::from)
        .ok_or_else(|| VvcCodecError::picture("missing DPB parameters"))
}

// §§8.3.1, Eqs. (205)–(206). Use wide signed values through both the
// negative wrap and the explicit-cycle product; only the final POC is i32.
pub(crate) fn derive_poc(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coded_poc_ranges_merge_in_any_order_without_wrapping_the_signed_domain() {
        let mut coded = CodedPocs::default();
        for poc in [
            i32::MIN,
            i32::MAX,
            -1,
            2,
            -2,
            0,
            1,
            i32::MIN + 1,
            i32::MAX - 1,
        ] {
            coded.insert(poc).unwrap();
        }
        assert_eq!(
            coded.ranges,
            BTreeMap::from([(i32::MIN, i32::MIN + 1), (-2, 2), (i32::MAX - 1, i32::MAX)])
        );
        assert_eq!(coded.highest(), Some(i32::MAX));
        for duplicate in [i32::MIN, -2, 0, 2, i32::MAX] {
            assert!(matches!(
                coded.insert(duplicate),
                Err(VvcCodecError::InvalidPicture {
                    reason: "duplicate picture order count"
                })
            ));
        }
    }

    #[test]
    fn sparse_cvs_exhaustion_preserves_history_and_allows_merging_at_the_limit() {
        let mut coded = CodedPocs::default();
        let next = 2 * CodedPocs::MAX_RANGES as i32;
        for poc in (0..next).step_by(2) {
            coded.insert(poc).unwrap();
        }
        assert!(matches!(
            coded.insert(next),
            Err(VvcCodecError::Unsupported { .. })
        ));
        assert!(matches!(
            coded.insert(0),
            Err(VvcCodecError::InvalidPicture { .. })
        ));
        coded.insert(-1).unwrap();
        coded.insert(next - 1).unwrap();
        coded.insert(1).unwrap();
        assert_eq!(coded.ranges.len(), CodedPocs::MAX_RANGES - 1);
        coded.insert(next + 1).unwrap();
        assert_eq!(coded.ranges.len(), CodedPocs::MAX_RANGES);
        assert_eq!(coded.highest(), Some(next + 1));
    }
}
