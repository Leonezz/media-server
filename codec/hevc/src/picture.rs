//! Base-layer HEVC picture order and reference reconstruction (H.265 §§8.1.3,
//! 8.3.1–8.3.4). Call once per access unit in decoding order, with opaque IDs.

mod boundary;
mod dpb;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub use boundary::PictureBoundary;
pub use codec_h26x::annexb::NalPlacement;
use wire_codec::WireCodecError;

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::HevcNaluType,
    slice::{SliceSegment, SliceSps, SliceType},
};
use dpb::Dpb;

fn invalid(reason: &'static str) -> HevcCodecError {
    WireCodecError::InvalidData(reason).into()
}

/// A long-term entry can identify a picture by LSB alone. In particular, a
/// missing long-term picture need not have a recoverable full POC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceTarget {
    ShortTerm(i64),
    LongTerm(i64),
    LongTermLsb(u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    pub target: ReferenceTarget,
    /// False for StFoll and LtFoll, which are retained for subsequent pictures.
    pub used: bool,
    pub id: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub pps_id: u8,
    /// IRAP from which this picture can be reconstructed. A continuous
    /// RASL needs the preceding GOP. A skipped RASL has no decode start.
    pub decode_start: Option<u32>,
    pub poc: i64,
    /// VUI of the SPS used by this picture's first slice.
    pub video_signal: Option<codec_h26x::VideoSignal>,
    /// Active SPS syntax for this picture's prefix SEI.
    pub timing: crate::timing::TimingContext,
    /// pic_output_flag from the first independent slice, inferred true when absent.
    pub output: bool,
    pub temporal_id: u8,
    /// Reference status within this temporal sub-layer. A higher temporal
    /// sub-layer can still reference a sub-layer non-reference picture.
    pub is_reference: bool,
    /// The prior decoded reference buffer was cleared before RPS resolution.
    pub reset: bool,
    pub skipped_rasl: bool,
    pub rps: Vec<Reference>,
    /// One result for each VCL NAL, including dependent segments.
    pub slices: Vec<SliceReferences>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SliceReferences {
    pub slice_type: SliceType,
    pub dependent: bool,
    pub lists: [Vec<Option<u32>>; 2],
}

impl HevcNaluType {
    const fn is_rasl(self) -> bool {
        matches!(self, Self::RaslN | Self::RaslR)
    }

    const fn is_radl(self) -> bool {
        matches!(self, Self::RadlN | Self::RadlR)
    }

    const fn is_slnr(self) -> bool {
        matches!(
            self,
            Self::TrailN | Self::TsaN | Self::StsaN | Self::RadlN | Self::RaslN
        )
    }
}

#[derive(Clone, Debug)]
struct Sequence {
    sps: Arc<SliceSps>,
    prev_tid0: i64,
    irap: HevcNaluType,
    irap_id: u32,
    previous_irap: Option<u32>,
    irap_poc: i64,
    no_rasl_output: bool,
    trailing: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PictureTracker {
    sequence: Option<Sequence>,
    dpb: Dpb,
    // Random-access RASLs can refer to one another. Inspect those links
    // without evicting the CRA/BLA from the decodable picture buffer.
    skipped_dpb: Option<Dpb>,
    // H.265 §7.4.7.1 setOfPrevPocVals, indexed by at most 16 bits. None
    // denotes two or more different full POCs sharing this LSB.
    recent: HashMap<u16, Option<i64>>,
}

impl PictureTracker {
    /// Retained picture IDs and long-term flags in the decoded buffer. Skipped
    /// RASLs only advance a separate list-resolution history.
    pub fn retained_references(&self) -> impl Iterator<Item = (u32, bool)> + '_ {
        self.dpb.entries()
    }

    /// No partial update is published on a broken access unit. Restart at
    /// the next IRAP instead of resolving POCs against stale captures.
    pub fn push(
        &mut self,
        id: u32,
        segments: impl IntoIterator<Item = HevcCodecResult<SliceSegment>>,
    ) -> HevcCodecResult<Picture> {
        let result = self.advance(id, segments.into_iter());
        if result.is_err() {
            *self = Self::default();
        }
        result
    }

    fn advance(
        &mut self,
        id: u32,
        mut segments: impl Iterator<Item = HevcCodecResult<SliceSegment>>,
    ) -> HevcCodecResult<Picture> {
        use HevcNaluType::*;
        let first = segments
            .next()
            .ok_or_else(|| invalid("no HEVC slice segments"))??;
        let header = first
            .independent
            .as_ref()
            .filter(|_| first.address == 0)
            .ok_or_else(|| invalid("missing first HEVC slice segment"))?;
        let output = first
            .coding
            .as_ref()
            .ok_or_else(|| invalid("missing HEVC picture output flag"))?
            .output;
        let ty = first.nal_type;
        let tid = first.temporal_id;
        let sps = &first.sps;
        let modulus = 1i64 << sps.poc_lsb_bits;
        let lsb = i64::from(header.poc_lsb);
        let reset = ty.is_idr()
            || matches!(ty, BlaWLp | BlaWRadl | BlaNLp)
            || (ty == CraNut && self.sequence.is_none());
        if tid == 0 && matches!(ty, TsaN | TsaR | StsaN | StsaR) {
            return Err(invalid("TSA or STSA at HEVC temporal layer zero"));
        }
        let poc = if reset {
            self.dpb = Dpb::default();
            self.recent.clear();
            lsb
        } else {
            let prev = self
                .sequence
                .as_ref()
                .ok_or_else(|| invalid("no preceding HEVC IRAP"))?;
            if prev.sps != *sps {
                return Err(invalid("HEVC SPS changed inside a coded video sequence"));
            }
            let poc = derive_poc(prev.prev_tid0, lsb, modulus)?;
            if ty == CraNut && poc <= prev.irap_poc {
                return Err(invalid(
                    "HEVC CRA does not follow the preceding IRAP in output order",
                ));
            }
            if poc == prev.prev_tid0
                || self.dpb.contains(poc)
                || self.skipped_dpb.as_ref().is_some_and(|d| d.contains(poc))
            {
                return Err(invalid("duplicate HEVC picture order count"));
            }
            poc
        };
        if ty.is_irap() {
            if header.rps.num_pic_total_curr() != 0 {
                return Err(invalid("HEVC IRAP uses prior references"));
            }
            self.sequence = Some(Sequence {
                sps: sps.clone(),
                prev_tid0: poc,
                irap: ty,
                irap_id: id,
                previous_irap: self.sequence.as_ref().filter(|_| !reset).map(|s| s.irap_id),
                irap_poc: poc,
                no_rasl_output: reset,
                trailing: false,
            });
        }
        let seq = self
            .sequence
            .as_mut()
            .ok_or_else(|| invalid("missing HEVC sequence"))?;
        if ty.is_rasl() || ty.is_radl() {
            if seq.trailing
                || poc >= seq.irap_poc
                || (ty.is_rasl() && !matches!(seq.irap, CraNut | BlaWLp))
                || (ty.is_radl() && matches!(seq.irap, IdrNLp | BlaNLp))
            {
                return Err(invalid("invalid HEVC leading picture"));
            }
        } else if !ty.is_irap() {
            seq.trailing = true;
            if poc <= seq.irap_poc {
                return Err(invalid("HEVC trailing picture precedes its IRAP"));
            }
        }

        // All independent slices share the picture's RPS and pre-picture
        // buffer, but may have different active counts and list modifications.
        let skipped_rasl = ty.is_rasl() && seq.no_rasl_output;
        let buffer = if skipped_rasl {
            self.skipped_dpb.as_ref().unwrap_or(&self.dpb)
        } else {
            &self.dpb
        };
        for lt in &header.rps.long_term {
            if lt.delta_msb_cycle.is_none() && self.recent.get(&lt.poc_lsb) == Some(&None) {
                return Err(invalid(
                    "ambiguous HEVC long-term POC LSB since prevTid0Pic",
                ));
            }
        }
        let (rps, mut next) = buffer.resolve(&first, poc, modulus, &header.rps)?;
        // §8.3.4. The pre-filter version is a local list entry. It
        // never becomes an extra persistent RPS or DPB entry.
        let current = first.pps.screen.current.then_some(id);
        let mut collocated = None;
        let mut resolve = |segment: &SliceSegment, slice: &crate::slice::IndependentSlice| {
            let refs = dpb::lists(slice, &rps, current)?;
            // §7.4.7.1. Temporal prediction must use one other picture
            // across all independent segments, even after list edits.
            if let Some((list, index)) = segment.coding.as_ref().and_then(|c| c.collocated) {
                let target = refs
                    .lists
                    .get(list)
                    .and_then(|v| v.get(index))
                    .ok_or_else(|| invalid("invalid HEVC collocated reference index"))?;
                if let Some(target) = *target
                    && (current == Some(target)
                        || collocated.replace(target).is_some_and(|old| old != target))
                {
                    return Err(invalid("invalid HEVC collocated picture"));
                }
            }
            Ok(refs)
        };
        let mut slices = vec![resolve(&first, header)?];
        let mut addresses = HashSet::new();
        for segment in segments {
            let segment = segment?;
            if !boundary::same_picture(&first, &segment) || !addresses.insert(segment.address) {
                return Err(invalid("inconsistent HEVC segments in one access unit"));
            }
            slices.push(if let Some(slice) = &segment.independent {
                resolve(&segment, slice)?
            } else {
                let mut inherited = slices.last().expect("first segment").clone();
                inherited.dependent = true;
                inherited
            });
        }

        // A random-access RASL may reference pictures outside this capture.
        // Inspect its lists without changing the random-access anchor.
        next.insert(&first, poc, id);
        if skipped_rasl {
            self.skipped_dpb = Some(next);
        } else {
            // Only decoded pictures participate in long-term LSB ambiguity.
            let update_tid0 = tid == 0 && !ty.is_slnr() && !ty.is_radl() && !ty.is_rasl();
            if update_tid0 {
                seq.prev_tid0 = poc;
                self.recent.clear();
            }
            for value in next.pocs().filter(|v| update_tid0 || *v == poc) {
                let old = self
                    .recent
                    .entry(value.rem_euclid(modulus) as u16)
                    .or_insert(Some(value));
                if *old != Some(value) {
                    *old = None;
                }
            }
            // Decoding order can interleave RADL and RASL for one IRAP.
            if !ty.is_radl() {
                self.skipped_dpb = None;
            }
            self.dpb = next;
        }
        Ok(Picture {
            video_signal: sps.vui.as_ref().and_then(crate::vui::Vui::signal),
            timing: crate::timing::TimingContext::from_sps(sps, first.layers),
            output,
            pps_id: first.pps_id,
            decode_start: if ty.is_rasl() {
                seq.previous_irap
            } else {
                Some(seq.irap_id)
            },
            poc,
            temporal_id: tid,
            is_reference: !ty.is_slnr(),
            reset,
            skipped_rasl,
            rps,
            slices,
        })
    }
}

fn derive_poc(previous: i64, lsb: i64, modulus: i64) -> HevcCodecResult<i64> {
    let prev_lsb = previous.rem_euclid(modulus);
    let delta = lsb - prev_lsb;
    let wrap = if delta <= -modulus / 2 {
        modulus
    } else if delta > modulus / 2 {
        -modulus
    } else {
        0
    };
    i32::try_from(previous + delta + wrap)
        .map(i64::from)
        .map_err(|_| invalid("HEVC picture order count out of range"))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use wire_codec::WireEncode;

    use super::*;
    use crate::{
        nalu::HevcNaluType::*,
        params::{HevcPps, HevcSps},
        ptl::{HevcRbspProfileTierLevel, HevcSubLayer},
        slice::{HevcParameterSets, LongTermPic, ShortTermPic},
    };

    // Start with a parsed header. A four-bit POC makes wrap and LSB
    // collisions testable in a handful of pictures.
    fn segment(ty: HevcNaluType, lsb: u16, refs: &[(i32, bool)]) -> SliceSegment {
        let dim = NonZeroU32::new(192).unwrap();
        let sps = HevcSps::minimal_main(dim, dim, Default::default());
        let mut sets = HevcParameterSets::default();
        assert!(sets.observe_bytes(sps.to_nalu().encode_to_bytes().unwrap()));
        assert!(sets.observe_bytes(HevcPps::default().to_nalu().encode_to_bytes().unwrap()));
        let mut s = sets.parse_slice(&[0x26, 1, 0xef, 0xca, 0xba]).unwrap();
        let config = Arc::make_mut(&mut s.sps);
        config.poc_lsb_bits = 4;
        config.max_dec_pic_buffering = 5;
        config.sps.profile_tier_level = HevcRbspProfileTierLevel::try_new(
            config.sps.profile_tier_level.general,
            vec![HevcSubLayer::default()],
        )
        .unwrap();
        s.nal_type = ty;
        let h = s.independent.as_mut().unwrap();
        h.poc_lsb = lsb;
        h.rps.short_term = refs
            .iter()
            .map(|&(delta_poc, used)| ShortTermPic { delta_poc, used })
            .collect();
        if refs.iter().any(|r| r.1) {
            h.slice_type = SliceType::P;
            h.active_refs = [1, 0];
        }
        s
    }

    fn push(t: &mut PictureTracker, id: u32, s: SliceSegment) -> Picture {
        t.push(id, [Ok(s)]).unwrap()
    }

    #[test]
    fn a_non_output_picture_still_fills_a_reference_slot_and_all_slices_must_agree() {
        let mut idr = segment(IdrNLp, 0, &[]);
        idr.coding.as_mut().unwrap().output = false;
        let mut tracker = PictureTracker::default();
        assert!(!push(&mut tracker, 0, idr.clone()).output);
        let next = push(&mut tracker, 1, segment(TrailR, 1, &[(-1, true)]));
        assert!(next.output);
        assert_eq!(next.slices[0].lists[0], [Some(0)]);
        let mut another = idr.clone();
        another.address = 1;
        assert!(
            PictureTracker::default()
                .push(0, [Ok(idr.clone()), Ok(another.clone())])
                .is_ok()
        );
        another.coding.as_mut().unwrap().output = true;
        assert!(
            PictureTracker::default()
                .push(0, [Ok(idr), Ok(another)])
                .is_err()
        );
    }

    #[test]
    fn continuous_cra_must_advance_the_irap_poc() {
        let mut tracker = PictureTracker::default();
        push(&mut tracker, 0, segment(CraNut, 6, &[]));
        assert!(tracker.push(1, [Ok(segment(CraNut, 5, &[]))]).is_err());
        // After discontinuity this is a new random access point.
        assert_eq!(push(&mut tracker, 2, segment(CraNut, 5, &[])).poc, 5);
    }

    #[test]
    fn skipped_rasl_never_enters_the_decoded_poc_history() {
        let mut t = PictureTracker::default();
        push(&mut t, 0, segment(CraNut, 6, &[]));
        assert!(push(&mut t, 1, segment(RaslR, 2, &[(4, true)])).skipped_rasl);
        assert_eq!(t.recent, HashMap::from([(6, Some(6))]));
        push(&mut t, 2, segment(RadlR, 5, &[(1, true)]));
        let decoded = t.recent.clone();
        assert!(decoded.contains_key(&5));
        assert!(push(&mut t, 3, segment(RaslN, 3, &[(-1, true)])).skipped_rasl);
        assert_eq!(t.recent, decoded);
    }

    #[test]
    fn interleaved_radl_preserves_skipped_rasl_references_until_trailing_picture() {
        let mut t = PictureTracker::default();
        push(&mut t, 0, segment(CraNut, 6, &[]));
        assert!(push(&mut t, 1, segment(RaslR, 2, &[(4, true)])).skipped_rasl);
        assert!(t.clone().push(2, [Ok(segment(RaslR, 2, &[]))]).is_err());
        let radl = push(&mut t, 2, segment(RadlR, 5, &[(1, true)]));
        assert_eq!(radl.slices[0].lists[0], [Some(0)]);
        let rasl = push(&mut t, 3, segment(RaslR, 3, &[(-1, true)]));
        assert!(rasl.skipped_rasl);
        assert_eq!(rasl.slices[0].lists[0], [Some(1)]);
        let trailing = push(&mut t, 4, segment(TrailR, 7, &[(-1, true)]));
        assert_eq!(trailing.slices[0].lists[0], [Some(0)]);
        assert!(t.skipped_dpb.is_none());
    }

    #[test]
    fn poc_wrap_uses_only_eligible_tid_zero_pictures() {
        let mut t = PictureTracker::default();
        for (id, ty, lsb, tid, poc) in [
            (0, IdrNLp, 0, 0, 0),
            (1, TrailR, 8, 0, 8),
            (2, TrailR, 14, 0, 14),
            (3, TrailN, 6, 0, 22),
            (4, TrailR, 5, 1, 21),
            (5, TrailR, 11, 0, 11),
            (6, CraNut, 2, 0, 18),
            (7, BlaNLp, 2, 0, 2),
            (8, IdrWRadl, 0, 0, 0),
            (9, RadlR, 15, 0, -1),
            (10, TrailR, 8, 0, 8),
        ] {
            let mut s = segment(ty, lsb, &[]);
            s.temporal_id = tid;
            assert_eq!(push(&mut t, id, s).poc, poc);
        }
    }

    #[test]
    fn current_picture_occupies_the_last_default_l0_slot_but_respects_edits() {
        let mut header = segment(TrailR, 4, &[(-2, true), (2, true)])
            .independent
            .unwrap();
        header.slice_type = SliceType::B;
        header.active_refs = [2, 2];
        let rps = [(2, 7), (6, 8)].map(|(poc, id)| Reference {
            target: ReferenceTarget::ShortTerm(poc),
            used: true,
            id: Some(id),
        });
        let (a, b, current) = (Some(7), Some(8), Some(9));
        let lists = dpb::lists(&header, &rps, current).unwrap();
        assert_eq!(lists.lists, [vec![a, current], vec![b, a]]);
        header.modifications = [vec![1, 0], vec![2, 0]];
        assert_eq!(
            dpb::lists(&header, &rps, current).unwrap().lists,
            [vec![b, a], vec![current, b]]
        );
        header.modifications[0][1] = 3;
        assert!(dpb::lists(&header, &rps, current).is_err());
    }

    #[test]
    fn current_picture_never_supplies_temporal_motion_or_exceeds_the_dpb() {
        let mut first = segment(IdrNLp, 0, &[]);
        Arc::make_mut(&mut first.sps).screen.current = true;
        Arc::make_mut(&mut first.pps).screen.current = true;
        let h = first.independent.as_mut().unwrap();
        h.slice_type = SliceType::P;
        h.active_refs = [1, 0];
        assert!(first.pps.two_versions(&first.sps));
        let mut t = PictureTracker::default();
        let pic = push(&mut t, 0, first.clone());
        assert_eq!(pic.slices[0].lists[0], [Some(0)]);
        assert!(pic.rps.is_empty());
        let mut invalid = first.clone();
        invalid.coding.as_mut().unwrap().collocated = Some((0, 0));
        assert!(t.push(1, [Ok(invalid)]).is_err());
        Arc::make_mut(&mut first.sps).max_dec_pic_buffering = 1;
        assert!(t.push(1, [Ok(first.clone())]).is_err());
        Arc::make_mut(&mut first.sps).max_dec_pic_buffering = 2;
        assert_eq!(push(&mut t, 1, first).slices[0].lists[0], [Some(1)]);
    }

    #[test]
    fn independent_list_edits_are_inherited_only_by_their_dependent_segments() {
        let mut t = PictureTracker::default();
        push(&mut t, 10, segment(IdrNLp, 0, &[]));
        push(&mut t, 11, segment(TrailR, 4, &[(-4, true)]));
        let mut first = segment(TrailR, 2, &[(-2, true), (2, true)]);
        let h = first.independent.as_mut().unwrap();
        h.slice_type = SliceType::B;
        h.active_refs = [3, 2];
        let mut second = first.clone();
        second.address = 1;
        second.independent.as_mut().unwrap().modifications = [vec![1, 1, 0], vec![1, 0]];
        let mut third = second.clone();
        third.address = 2;
        third.independent = None;
        let pic = t.push(12, [Ok(first), Ok(second), Ok(third)]).unwrap();
        let (a, b) = (Some(10), Some(11));
        assert_eq!(pic.slices[0].lists, [vec![a, b, a], vec![b, a]]);
        assert_eq!(pic.slices[1].lists, [vec![b, b, a], vec![a, b]]);
        assert!(!pic.slices[1].dependent);
        assert!(pic.slices[2].dependent);
        assert_eq!(pic.slices[2].lists, pic.slices[1].lists);
        let mut s = segment(TrailR, 3, &[(-1, true), (-2, true), (-3, true)]);
        s.independent.as_mut().unwrap().active_refs = [3, 0];
        assert_eq!(push(&mut t, 13, s).slices[0].lists[0], [Some(12), None, a]);
    }

    fn long_term(lsb: u16, cycle: Option<u32>) -> SliceSegment {
        let mut s = segment(TrailR, lsb, &[]);
        let h = s.independent.as_mut().unwrap();
        h.slice_type = SliceType::P;
        h.active_refs = [1, 0];
        h.rps.long_term.push(LongTermPic {
            poc_lsb: 0,
            delta_msb_cycle: cycle,
            used: true,
        });
        s
    }

    #[test]
    fn long_term_lookup_needs_a_cycle_after_an_lsb_collision() {
        let mut t = PictureTracker::default();
        push(&mut t, 10, segment(IdrNLp, 0, &[]));
        let pic = push(&mut t.clone(), 11, long_term(1, None));
        assert_eq!(pic.rps[0].target, ReferenceTarget::LongTermLsb(0));
        assert_eq!(pic.rps[0].id, Some(10));
        push(&mut t, 11, segment(TrailR, 8, &[(-8, false)]));
        push(&mut t, 12, segment(TrailR, 0, &[(-16, false)]));
        // Evict POC 16 without updating prevTid0Pic. Both 0 and 16 still
        // belong to setOfPrevPocVals, though only one remains buffered.
        let mut high = segment(TrailR, 1, &[(-17, false)]);
        high.temporal_id = 1;
        push(&mut t, 13, high);
        assert!(t.clone().push(14, [Ok(long_term(2, None))]).is_err());
        let pic = push(&mut t, 14, long_term(2, Some(1)));
        assert_eq!(pic.rps[0].target, ReferenceTarget::LongTerm(0));
        assert_eq!(pic.slices[0].lists[0], [Some(10)]);
        assert!(t.retained_references().any(|e| e == (10, true)));
        // Short-term lookup must not silently demote a long-term picture.
        let next = push(&mut t, 15, segment(TrailR, 3, &[(-19, true)]));
        assert_eq!(next.slices[0].lists[0], [None]);
    }

    #[test]
    fn invalid_segments_and_overlapping_missing_targets_break_the_chain() {
        let mut t = PictureTracker::default();
        let first = segment(TrailR, 1, &[(-1, true)]);
        assert!(t.push(0, [Ok(first.clone())]).is_err());
        push(&mut t, 1, segment(IdrNLp, 0, &[]));
        let mut other = first.clone();
        other.address = 1;
        assert!(t.clone().push(2, [Ok(other.clone())]).is_err());
        assert!(
            t.clone()
                .push(2, [Ok(first.clone()), Ok(other.clone()), Ok(other.clone())])
                .is_err()
        );
        other.independent.as_mut().unwrap().poc_lsb = 2;
        assert!(t.push(2, [Ok(first.clone()), Ok(other)]).is_err());
        assert!(t.push(3, [Ok(first)]).is_err());
        push(&mut t, 4, segment(CraNut, 1, &[]));
        let mut missing = long_term(2, None);
        missing
            .independent
            .as_mut()
            .unwrap()
            .rps
            .short_term
            .push(ShortTermPic {
                delta_poc: -2,
                used: false,
            });
        assert!(t.push(5, [Ok(missing)]).is_err());
    }

    #[test]
    fn non_reference_status_is_relative_to_the_temporal_sub_layer() {
        let mut t = PictureTracker::default();
        push(&mut t, 0, segment(IdrNLp, 0, &[]));
        assert!(!push(&mut t, 1, segment(TrailN, 1, &[])).is_reference);
        assert_eq!(t.retained_references().collect::<Vec<_>>(), [(1, false)]);
        let mut next = segment(TrailR, 2, &[(-1, true)]);
        assert!(t.clone().push(2, [Ok(next.clone())]).is_err());
        next.temporal_id = 1;
        assert_eq!(push(&mut t, 2, next).slices[0].lists[0], [Some(1)]);
        let mut switch = segment(StsaR, 3, &[(-1, false)]);
        switch.temporal_id = 1;
        push(&mut t, 3, switch);
        let mut invalid = segment(TrailR, 4, &[(-2, true)]);
        invalid.temporal_id = 1;
        assert!(t.push(4, [Ok(invalid)]).is_err());
    }
}
