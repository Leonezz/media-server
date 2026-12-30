//! H.266 §§7.4.3.1, 7.4.4.1–2. Each actual OLS in each CVS must
//! satisfy one whole DCI PTL. Neither intersect the alternatives nor
//! choose a new alternative for each picture.
use super::{Constraints, Limits, NAMES, PictureLimit, TimingOls, enabled, level};
use crate::access::{MAX_OLS_INDEX, config::ProfileUpdates};
use crate::params::SPS_VPS_ID_BITS;
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcProfileTierLevel,
    VvcSyntax,
};
use bytes::Bytes;
use std::sync::Arc;

// A single AU may contain several pictures, each with several slices.
// The layer mask is per OLS after C.6 filtering, never a raw NAL count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
enum PictureCount {
    #[default]
    One,
    SeveralInAu,
    SeveralAus,
}

impl PictureCount {
    fn observed(earlier_au: bool, layers: u64) -> Self {
        if earlier_au {
            Self::SeveralAus
        } else if layers.count_ones() > 1 {
            Self::SeveralInAu
        } else {
            Self::One
        }
    }

    fn violation(self, limit: PictureLimit) -> Option<&'static str> {
        match limit {
            PictureLimit::OneAu if self == Self::SeveralAus => {
                Some("gci_one_au_only_constraint_flag")
            }
            PictureLimit::Still if self != Self::One => {
                Some("Still Picture profile allows only one picture")
            }
            _ => None,
        }
    }
}

// Facts form a partial order: a PTL covering the union covers each
// constituent. The converse does not hold for separate OLSs or CVSs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(in crate::access) struct Evidence {
    enabled: u64,
    kinds: u16,
    depth_minus8: u8,
    chroma: u8,
    ctu: u8,
    shape: level::Shape,
    hrd: level::Hrd,
    partition: Option<codec_h26x::VvcLevelIdc>,
    multilayer: bool,
    dependent: bool,
    mixed: bool,
    delayed: bool,
    standalone: bool,
    multiple: bool,
    aps: bool,
    count: PictureCount,
}

impl Evidence {
    pub(super) fn bound(
        s: &super::VvcSequenceHeader,
        pps: Option<&super::VvcPictureParameters>,
        partition: Option<codec_h26x::VvcLevelIdc>,
    ) -> Self {
        let p = &s.prefix;
        Self {
            enabled: enabled(s, pps),
            depth_minus8: p.sample_format.expect("bound SPS").sps_bitdepth_minus8,
            chroma: p.sps_chroma_format_idc as u8,
            ctu: p.sps_log2_ctu_size_minus5,
            partition,
            ..Self::default()
        }
    }

    pub(super) fn with_level(mut self, required: level::Required) -> Self {
        self.shape = required.shape;
        self.hrd = required.hrd;
        self
    }

    pub(super) fn check(&self, limits: &Limits) -> Constraints {
        let violation = if self.depth_minus8 + limits.depth > 8 {
            Some("gci_sixteen_minus_max_bitdepth_constraint_idc")
        } else if self.chroma + limits.chroma > 3 {
            Some("gci_three_minus_max_chroma_format_constraint_idc")
        } else if self.ctu + limits.ctu > 3 {
            Some("gci_three_minus_max_log2_ctu_size_constraint_idc")
        } else if self.enabled & limits.prohibited != 0 {
            let conflicts = self.enabled & limits.prohibited;
            Some(NAMES[conflicts.trailing_zeros() as usize])
        } else if limits.single_layer_sps && self.enabled & super::SPS_MULTILAYER != 0 {
            Some("profile excludes ptl_multilayer_enabled_flag in referenced SPS")
        } else if self.depth_minus8 + limits.profile_depth > 8 {
            Some("sps_bitdepth_minus8 exceeds profile limit")
        } else if limits.simple_chroma && self.chroma > 1 {
            Some("sps_chroma_format_idc exceeds profile limit")
        } else if limits.simple_chroma && self.enabled & super::PALETTE != 0 {
            Some("profile excludes sps_palette_enabled_flag")
        } else if limits.no_range_tools && self.enabled & super::RANGE_TOOLS != 0 {
            Some("profile excludes SPS range extension tools")
        } else {
            None
        };
        Constraints {
            violation,
            ..limits.slice
        }
    }

    pub(in crate::access) fn picture(
        mut self,
        independent: bool,
        mixed: bool,
        immediate: Option<bool>,
    ) -> Self {
        self.dependent = !independent;
        self.mixed = mixed;
        self.delayed = immediate == Some(false);
        self
    }

    pub(in crate::access) fn slice(
        mut self,
        ph: &crate::access::VvcPictureHeader,
        sh: &crate::access::VvcSliceHeader,
    ) -> Self {
        self.aps = ph.references_alf_aps(&sh.sh_alf_aps_id_luma, sh.sh_alf_aps_id_chroma);
        if sh.slice_type() != crate::access::VvcSliceType::I {
            self.enabled |= super::INTER;
        }
        self
    }

    fn union(self, other: Self) -> Self {
        Self {
            enabled: self.enabled | other.enabled,
            kinds: self.kinds | other.kinds,
            depth_minus8: self.depth_minus8.max(other.depth_minus8),
            chroma: self.chroma.max(other.chroma),
            ctu: self.ctu.max(other.ctu),
            shape: self.shape.union(other.shape),
            hrd: self.hrd.union(other.hrd),
            partition: self.partition.max(other.partition),
            multilayer: self.multilayer || other.multilayer,
            dependent: self.dependent || other.dependent,
            mixed: self.mixed || other.mixed,
            delayed: self.delayed || other.delayed,
            standalone: self.standalone || other.standalone,
            multiple: self.multiple || other.multiple,
            aps: self.aps || other.aps,
            count: self.count.max(other.count),
        }
    }

    fn covers(self, other: Self) -> bool {
        self.union(other) == self
    }

    fn covered_by(self, alternatives: &[Candidate]) -> bool {
        alternatives.iter().any(|c| {
            let constraints =
                self.check(&c.limits)
                    .for_picture(!self.dependent, Some(!self.delayed), self.mixed);
            (self.enabled & super::FIELDS == 0 || c.fields)
                && (!self.multilayer || c.multilayer)
                && (!self.aps || !constraints.no_aps)
                && (self.enabled & super::INTER == 0 || !constraints.intra_only)
                && c.level.covers(
                    self.shape.union(level::Shape::grid(self.partition)),
                    self.hrd,
                )
                && self.count.violation(c.picture_limit).is_none()
                && constraints.violation.is_none()
                && constraints
                    .check_types(self.kinds, !self.standalone, !self.multiple)
                    .is_ok()
        })
    }

    fn check_candidates(self, alternatives: &[Candidate]) -> VvcCodecResult<()> {
        if self.covered_by(alternatives) {
            return Ok(());
        }
        let fields = self.enabled & super::FIELDS != 0;
        let reason = if fields && !alternatives.iter().any(|p| p.fields) {
            "field picture excluded by every DCI profile"
        } else if self.multilayer && !alternatives.iter().any(|p| p.multilayer) {
            "multiple layers in one OLS excluded by every DCI profile"
        } else if self.multilayer
            && fields
            && !alternatives.iter().any(|p| p.fields && p.multilayer)
        {
            "no DCI profile permits both fields and multiple layers in one OLS"
        } else {
            "no DCI profile covers all constraints of this OLS"
        };
        Err(VvcCodecError::picture(reason))
    }
}

struct Candidate {
    level: level::Capability,
    picture_limit: PictureLimit,
    fields: bool,
    multilayer: bool,
    limits: Limits,
}

impl From<&VvcProfileTierLevel> for Candidate {
    fn from(ptl: &VvcProfileTierLevel) -> Self {
        Self {
            level: level::Capability::bound(ptl),
            picture_limit: PictureLimit::for_profile(Some(ptl)),
            fields: !ptl.ptl_frame_only_constraint_flag,
            multilayer: ptl.ptl_multilayer_enabled_flag,
            limits: Limits::for_profile(ptl).unwrap_or_default(),
        }
    }
}

// §7.4.3.1 describes first-AU or external delivery. In a fragment
// the first observed copy may be later. Until then retain only
// incomparable requirements from the OLSs actually seen.
// Allow an entire maximum-size VPS worth of distinct OLSs (§7.3.2.3).
const HISTORY: usize = u8::MAX as usize + 2;

#[derive(Default, Clone)]
struct Earlier {
    exact: Option<Arc<Vec<Evidence>>>,
    excess: Option<Evidence>,
}

impl Earlier {
    fn remember(&mut self, facts: Evidence) {
        if facts.kinds == 0
            || self
                .exact
                .as_ref()
                .is_some_and(|v| v.iter().any(|p| p.covers(facts)))
        {
            return;
        }
        let exact = Arc::make_mut(self.exact.get_or_insert_default());
        exact.retain(|p| !facts.covers(*p));
        if exact.len() < HISTORY {
            if exact.len() == exact.capacity() {
                let more = exact.len().max(1).min(HISTORY - exact.len());
                exact.reserve_exact(more);
            }
            exact.push(facts);
        } else {
            // No limit on the number of CVSes in streams without DCI.
            self.excess = Some(self.excess.unwrap_or_default().union(facts));
        }
    }

    fn check(&self, alternatives: &[Candidate]) -> VvcCodecResult<()> {
        if let Some(exact) = &self.exact {
            for facts in exact.iter() {
                facts.check_candidates(alternatives)?;
            }
        }
        if let Some(excess) = self.excess
            && !excess.covered_by(alternatives)
        {
            // With just one candidate the union is exact: every condition
            // is a prohibition on a single fact. With alternatives the
            // omitted OLSs might have used different PTLs.
            if alternatives.len() == 1 {
                return excess.check_candidates(alternatives);
            }
            return Err(VvcCodecError::unsupported(
                "late DCI needs more distinct OLS histories",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
struct OlsPictures {
    layers: u64,
    facts: Evidence,
    grids: level::Grids,
    // A known active OLS can reject a prefix APS before its first VCL.
    active: bool,
    prior_au: bool,
    limit: PictureLimit,
    prior_cvs: bool,
}

impl OlsPictures {
    fn check(&self, candidates: &[Candidate]) -> VvcCodecResult<()> {
        if self.active {
            self.facts.check_candidates(candidates)?;
        }
        Ok(())
    }

    fn include(
        &mut self,
        layers: u64,
        complete: bool,
        allow_multilayer: bool,
        mut facts: Evidence,
        candidates: Option<&[Candidate]>,
    ) -> VvcCodecResult<()> {
        self.layers = layers;
        if complete {
            facts.count = PictureCount::observed(self.prior_au, layers);
        }
        self.active = true;
        facts.multilayer = layers.count_ones() > 1;
        if facts.multilayer && !allow_multilayer {
            return Err(VvcCodecError::picture(
                "multiple layers excluded by VPS profile",
            ));
        }
        if !self.facts.covers(facts) {
            self.facts = self.facts.union(facts);
            if let Some(candidates) = candidates {
                self.facts.check_candidates(candidates)?;
            }
        }
        Ok(())
    }
}

// §§7.4.4.1–2. A PTL in a parameter set may still govern the same
// OlsInScope in a later CVS. Track only its live declaration, independently
// of DCI alternatives (one candidate per CVS and OLS, §7.4.3.1).
#[derive(Clone, Copy)]
enum PtlSlot {
    Sps(u8),
    Vps(u8),
}

const VPS_SLOTS: usize = (1 << SPS_VPS_ID_BITS) - 1;
const OLS_WORDS: usize = MAX_OLS_INDEX as usize / u64::BITS as usize + 1;

#[derive(Clone, Copy, Default)]
struct VpsUsage {
    used: [u64; OLS_WORDS],
    tid0: u64,
    refresh: u64,
}

#[derive(Clone, Default)]
struct PictureHistory {
    slot: Option<PtlSlot>,
    sps: u16,
    vps: Option<Box<[VpsUsage; VPS_SLOTS]>>,
}

impl PictureHistory {
    // The first retained VCL consumes the allowance. A bare, externally
    // delimited AU with no parameter history cannot prove earlier use.
    fn observe(
        &mut self,
        picture: &mut OlsPictures,
        ols: &TimingOls,
        index: usize,
        header: crate::VvcNaluHeader,
        immediate: bool,
    ) -> bool {
        match self.slot {
            Some(PtlSlot::Sps(id)) => {
                let mask = 1 << id;
                if picture.layers == 0 {
                    picture.prior_cvs = self.sps & mask != 0;
                    self.sps |= mask;
                }
                true
            }
            Some(PtlSlot::Vps(id)) => {
                let slots = self.vps.get_or_insert_with(Box::default);
                let slot = &mut slots[usize::from(id) - 1];
                if picture.layers == 0 {
                    let word = &mut slot.used[index / u64::BITS as usize];
                    let mask = 1 << (index % u64::BITS as usize);
                    picture.prior_cvs = *word & mask != 0;
                    *word |= mask;
                }
                // §§7.4.2.2, 7.4.2.4.2: each present layer starts with
                // an IRAP or GDR at TID 0. Do not assume omitted layers.
                if header.temporal_id() == 0 {
                    let bit = crate::access::layers::bit(header.nuh_layer_id);
                    slot.tid0 |= bit;
                    if immediate {
                        slot.refresh |= bit;
                    }
                }
                ols.layers_observed(index, slot.tid0, slot.refresh)
            }
            None => false,
        }
    }
}

// Repeated slices of a PU have the same C.6 retention rule while
// the header and immediate-refresh class are unchanged. Charge a run
// together, but never defer a slice that could cross any OLS limit.
#[derive(Clone)]
struct SliceRun {
    header: VvcNaluHeader,
    immediate: bool,
    skipped: u32,
    room: u32,
}

/// Shared by the physical splitter, standalone assembler and external
/// AU extractor. A declared DCI is fixed until the bitstream ends.
#[derive(Clone, Default)]
pub(in crate::access) struct DciProfiles {
    declared: Option<(Bytes, Arc<[Candidate]>)>,
    earlier: Earlier,
    history: PictureHistory,
    single: OlsPictures,
    pictures: Vec<OlsPictures>,
    seen: Evidence,
    run: Option<SliceRun>,
    vcl: level::Witness,
    aps_layers: [u64; super::MAX_TEMPORAL_ID as usize + 1],
}

impl DciProfiles {
    pub fn observe(
        &mut self,
        ols: &TimingOls,
        nal: &VvcNalUnit,
        inferred: (VvcLayerId, u8, bool),
    ) -> VvcCodecResult<()> {
        // A small NAL may be a slice of a much larger transport record.
        self.observe_with(ols, nal, Some(inferred), |payload| {
            Bytes::copy_from_slice(payload)
        })
    }

    pub fn observe_with(
        &mut self,
        ols: &TimingOls,
        nal: &VvcNalUnit,
        inferred: Option<(VvcLayerId, u8, bool)>,
        retain: impl FnOnce(&Bytes) -> Bytes,
    ) -> VvcCodecResult<()> {
        let VvcSyntax::Dci(dci) = nal.syntax() else {
            return self.check_aps_presence(ols, nal.header(), inferred);
        };
        // §§7.4.2.1–2, 7.4.3.1. The DCI layer ID is unconstrained.
        if let Some((payload, _)) = &self.declared {
            if payload != nal.payload() {
                return Err(VvcCodecError::picture("DCI changed within a bitstream"));
            }
            return Ok(());
        }
        crate::access::config::check_budget(nal.encoded_len())?;
        let candidates: Arc<[_]> = dci
            .profile_tier_levels
            .iter()
            .map(Candidate::from)
            .collect();
        self.single.check(&candidates)?;
        for p in &self.pictures {
            p.check(&candidates)?;
        }
        self.earlier.check(&candidates)?;
        self.earlier = Earlier::default();
        self.declared = Some((retain(nal.payload()), candidates));
        Ok(())
    }

    /// Begin one complete AU. A new CVS supplies its own layer set.
    /// §§7.4.3.1, 7.4.4.1 and 8.1 allow a different VPS, OLS or PTL at
    /// a CVSS. A lone CLVSS inside a multi-layer CVS does not reset it.
    pub fn begin_au(&mut self, new_cvs: Option<u64>, ols: &TimingOls, inferred: PictureLimit) {
        self.run = None;
        let Some(layers) = new_cvs else {
            // Only VCL retained by C.6 can establish an earlier AU here.
            // In particular, an APS alone does not make an AU.
            for p in std::iter::once(&mut self.single).chain(&mut self.pictures) {
                p.prior_au = p.layers != 0;
                p.grids.begin_au();
            }
            return;
        };
        if self.declared.is_none() {
            self.earlier.remember(self.single.facts);
            for p in &self.pictures {
                self.earlier.remember(p.facts);
            }
        }
        self.aps_layers.fill(0);
        self.vcl = level::Witness::default();
        self.single = OlsPictures::default();
        self.pictures.clear();
        if ols.count() == 1 {
            self.single.active = layers != 0;
            self.single.limit = ols.picture_limit(0, inferred);
        } else {
            self.pictures.extend((0..ols.count()).map(|i| {
                OlsPictures {
                    limit: ols.picture_limit(i, PictureLimit::Unlimited),
                    active: ols
                        .layers(i as u16)
                        .is_some_and(|mask| mask & layers == mask),
                    ..OlsPictures::default()
                }
            }));
        }
    }

    /// Use the PU snapshot: the splitter can already have read replacement
    /// sets for a later AU. Equal retransmissions do not replace a slot.
    /// After a redefinition even reinstalling the old bytes is a new
    /// binding (§§7.4.3.3–4), so prior use is no longer established.
    pub fn bind_ptl(&mut self, updates: ProfileUpdates, vps: Option<&VvcNalUnit>, sps: u8) {
        self.history.sps &= !updates.changed_sps;
        if updates.changed_vps != 0
            && let Some(slots) = &mut self.history.vps
        {
            for (i, used) in slots.iter_mut().enumerate() {
                if updates.changed_vps & (1 << (i + 1)) != 0 {
                    *used = VpsUsage::default();
                }
            }
        }
        self.history.slot = Some(match vps {
            Some(vps) => PtlSlot::Vps(vps.parameter_set_id().expect("bound VPS")),
            None => PtlSlot::Sps(sps),
        });
    }

    fn check_aps_presence(
        &mut self,
        ols: &TimingOls,
        header: crate::VvcNaluHeader,
        inferred: Option<(VvcLayerId, u8, bool)>,
    ) -> VvcCodecResult<()> {
        if !ols.check_aps_presence(header, inferred)? {
            return Ok(());
        }
        // C.6 steps 3–4 use the APS's own layer and TID, even in a
        // different PU. Each pair has fixed membership throughout a CVS.
        let layer = header.nuh_layer_id;
        let tid = header.temporal_id();
        let bit = crate::access::layers::bit(layer);
        let seen = &mut self.aps_layers[usize::from(tid)];
        if *seen & bit != 0 {
            return Ok(());
        }
        *seen |= bit;
        for (index, _) in ols.picture_profiles(layer, tid, false) {
            let picture = self.pictures.get_mut(index).unwrap_or(&mut self.single);
            if !picture.facts.aps {
                picture.facts.aps = true;
                if let Some((_, candidates)) = &self.declared {
                    picture.check(candidates)?;
                }
            }
        }
        Ok(())
    }

    /// The first slice carries the proven tile count or its lower bound.
    /// A later slice must not charge the picture grid again.
    pub fn check_slice(
        &mut self,
        ols: &TimingOls,
        nal: &VvcNalUnit,
        first_tiles: Option<u32>,
        immediate: bool,
        mut facts: Evidence,
    ) -> VvcCodecResult<()> {
        let h = nal.header();
        facts.kinds = 1 << h.nal_unit_type as u8;
        facts.standalone = nal.picture_header().is_none();
        let immediate = immediate || h.nal_unit_type.is_irap();
        facts.multiple = first_tiles.is_none();
        if !facts.multiple {
            self.seen = facts;
        } else if !self.seen.covers(facts) {
            self.seen = self.seen.union(facts);
        } else if self.pictures.is_empty() {
            return Ok(());
        } else if let Some(run) = &mut self.run
            && run.header == h
            && run.immediate == immediate
            && run.skipped < run.room
        {
            run.skipped += 1;
            return Ok(());
        }
        if let Some(run) = self.run.take().filter(|run| run.skipped != 0) {
            let prev = run.header;
            for (index, _) in
                ols.picture_profiles(prev.nuh_layer_id, prev.temporal_id(), run.immediate)
            {
                self.pictures
                    .get_mut(index)
                    .unwrap_or(&mut self.single)
                    .grids
                    .add_skipped(run.skipped);
            }
        }
        let mut room = u32::MAX;
        let layer = h.nuh_layer_id;
        let new_vcl = self.vcl.observe(h, immediate);
        let applicable = ols.picture_profiles(layer, h.temporal_id(), immediate);
        let candidates = self.declared.as_ref().map(|(_, c)| c.as_ref());
        for (index, allow_multilayer) in applicable {
            let picture = self.pictures.get_mut(index).unwrap_or(&mut self.single);
            let layers = picture.layers | crate::access::layers::bit(layer);
            // An externally delimited AU may itself prove every layer,
            // even without any evidence from earlier CVSs.
            let scope = ols.layers(index as u16);
            let complete = scope.is_none_or(|mask| mask == layers);
            let mut facts = facts;
            if scope.is_some_and(|mask| mask.count_ones() > 1) {
                // A.4.1 replaces the SPS bounds with this OLS's VPS
                // geometry, DPB and HRD. The actual PPS still applies.
                let (new_grid, spare) =
                    picture
                        .grids
                        .observe(h, first_tiles, facts.partition.take());
                room = room.min(spare);
                facts = facts.with_level(if complete && (new_vcl || new_grid) {
                    ols.check_levels(index, &self.vcl, &picture.grids)?
                } else {
                    level::Required::default()
                });
            }
            if picture.limit != PictureLimit::Unlimited {
                let witnessed = self.history.observe(picture, ols, index, h, immediate);
                let count = PictureCount::observed(picture.prior_cvs || picture.prior_au, layers);
                if (complete || witnessed)
                    && let Some(reason) = count.violation(picture.limit)
                {
                    return Err(VvcCodecError::picture(reason));
                }
            }
            picture.include(layers, complete, allow_multilayer, facts, candidates)?;
        }
        self.run = (!self.pictures.is_empty()).then_some(SliceRun {
            header: h,
            immediate,
            skipped: 0,
            room,
        });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn required(enabled: u64) -> Evidence {
        Evidence {
            enabled,
            kinds: 1 << crate::VvcNaluType::TrailNut as u8,
            ..Default::default()
        }
    }

    fn candidate(prohibited: u64) -> Candidate {
        Candidate {
            level: level::Capability::Unknown,
            picture_limit: PictureLimit::Unlimited,
            fields: true,
            multilayer: true,
            limits: Limits {
                prohibited,
                ..Default::default()
            },
        }
    }

    #[test]
    fn no_dci_retains_only_incomparable_requirements() {
        assert!(size_of::<Evidence>() <= 32);
        let mut earlier = Earlier::default();
        for _ in 0..(HISTORY * 4) {
            for tools in [1, 2, 3, 1, 2] {
                earlier.remember(required(tools));
            }
        }
        assert_eq!(earlier.exact.as_deref().unwrap().as_slice(), &[required(3)]);
        assert!(earlier.excess.is_none());
        assert!(earlier.check(&[candidate(1), candidate(2)]).is_err());
    }

    #[test]
    fn late_dci_only_needs_an_upper_bound_proof_when_the_exact_history_overflows() {
        // One of each pair of nine tools is present. Distinct records
        // are incomparable and each can use one of two alternatives.
        let mut earlier = Earlier::default();
        let requirement = |i: u64| required(i | ((!i & 0x1ff) << 9));
        let alternatives = [candidate(1), candidate(1 << 9)];
        for i in 0..HISTORY as u64 {
            earlier.remember(requirement(i));
        }
        assert_eq!(earlier.exact.as_ref().unwrap().len(), HISTORY);
        assert!(earlier.excess.is_none());
        earlier.check(&alternatives).unwrap();
        earlier.remember(requirement(HISTORY as u64));
        earlier.check(&alternatives).unwrap();
        earlier.remember(requirement(HISTORY as u64 + 1));
        assert_eq!(earlier.exact.as_ref().unwrap().len(), HISTORY);
        assert!(matches!(
            earlier.check(&alternatives),
            Err(VvcCodecError::Unsupported { .. })
        ));
        earlier.check(&[candidate(0)]).unwrap();
        // This prohibited tool occurs only in the omitted history.
        earlier.remember(required(1 << 23));
        assert!(matches!(
            earlier.check(&[candidate(1 << 23)]),
            Err(VvcCodecError::InvalidPicture { .. })
        ));
        // A proven violation takes precedence over missing evidence.
        assert!(matches!(
            earlier.check(&[candidate(1)]),
            Err(VvcCodecError::InvalidPicture { .. })
        ));
    }
}
