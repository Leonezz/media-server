//! H.266 D.2.2. Ordering is per OLS index. Content agreement is also
//! required between OLSs with the same layers and sublayer counts.

mod buffering;
mod du;
mod operation;
mod picture;
mod subpicture;
pub(in crate::access) use buffering::{BpLimits, CvsBuffering};
pub(in crate::access) use operation::BpPictures;
use operation::VpsHrd;
pub(in crate::access) use subpicture::SliLayer;

use super::{Content, MAX_IDENTICAL, Scope, payload, rbsp};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType,
    access::{
        VvcTimingContext, VvcVideoParameters,
        constraints::{PictureLimit, level},
        inspection::TimingBindings,
    },
    params::MAX_TEMPORAL_ID,
};
use bytes::Bytes;
use codec_h26x::{VvcSeiMessages, VvcSeiTiming};
use std::{collections::HashMap, sync::Arc};

type SublayerMasks = [u64; MAX_TEMPORAL_ID as usize + 1];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ols {
    layers: u64,
    outputs: u64,
    multilayer_enabled: bool,
    picture_limit: PictureLimit,
    level: Option<u8>,
    level_limits: level::VpsLevels,
    ordinary: SublayerMasks,
    class: u16,
    hrd_index: Option<u8>,
    zero_dpb: bool,
}

/// Retain membership, temporal selection and equivalence from the VPS
/// bound for this picture. Prior AUs may use another VPS at the same ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::access) struct TimingOls {
    entries: Option<Arc<[Ols]>>,
    no_aps: Option<Arc<SublayerMasks>>,
    video: Option<BpLimits>,
    hrd: Option<Arc<VpsHrd>>,
}

impl TimingOls {
    pub(in crate::access) const INFERRED: Self = Self {
        entries: None,
        no_aps: None,
        video: None,
        hrd: None,
    };

    pub(in crate::access) fn explicit(video: &VvcVideoParameters) -> Self {
        // Within one VPS, sublayers is indexed by VPS layer number. Full
        // slice equality distinguishes absent layers from included layers
        // with Some(0), without using PTL, output flags or DPB settings.
        let mut classes = HashMap::new();
        let mut no_aps = SublayerMasks::default();
        let entries = video
            .output_layer_sets
            .iter()
            .enumerate()
            .map(|(index, ols)| {
                let class = *classes
                    .entry(ols.sublayers.as_slice())
                    .or_insert(index as u16);
                let mut layers = 0;
                let mut outputs = 0;
                let mut ordinary = SublayerMasks::default();
                for (i, need) in ols.sublayers.iter().enumerate() {
                    if let Some(need) = need {
                        let layer = 1u64 << video.layer_id(i).expect("VPS layer index").get();
                        layers |= layer;
                        if ols.vps_ols_output_layer_flag[i] {
                            outputs |= layer;
                        }
                        for mask in &mut ordinary[..usize::from(*need)] {
                            *mask |= layer;
                        }
                    }
                }
                let profile = video.profile_for_ols(index);
                // §§7.4.4.1–2, C.6 steps 2–4. An APS is forbidden if ANY
                // restricted OLS retains it, even in an AU without a VCL
                // picture of its layer. Cache the union once per VPS.
                let limits = profile.and_then(|p| p.known_constraints());
                if limits.is_some_and(|g| g.gci_no_aps_constraint_flag) {
                    for (mask, layers) in no_aps.iter_mut().zip(ordinary) {
                        *mask |= layers;
                    }
                }
                Ols {
                    layers,
                    outputs,
                    multilayer_enabled: profile.is_none_or(|p| p.ptl_multilayer_enabled_flag),
                    picture_limit: PictureLimit::for_profile(profile),
                    level: profile.map(|p| p.general_level_idc),
                    level_limits: level::VpsLevels::bound(video, index),
                    ordinary,
                    class,
                    hrd_index: ols.vps_ols_timing_hrd_idx,
                    zero_dpb: ols
                        .dpb
                        .and_then(|d| {
                            video
                                .dpb_parameters
                                .get(usize::from(d.vps_ols_dpb_params_idx))
                        })
                        .and_then(|table| table.sublayers.last())
                        .is_some_and(|d| d.dpb_max_dec_pic_buffering_minus1 == 0),
                }
            })
            .collect();
        Self {
            entries: Some(entries),
            no_aps: (no_aps != SublayerMasks::default()).then(|| Arc::new(no_aps)),
            video: Some(BpLimits::video(video)),
            hrd: VpsHrd::bind(video),
        }
    }

    /// §7.4.4.2 restricts NAL presence, not just the referenced APSs.
    /// Use the APS header itself, never the refresh status, layer or TID
    /// of its carrier. §7.4.3.4 infers the single OLS only without a VPS.
    /// Return true for an APS whose scope the caller can determine.
    /// Without a VPS, use the inferred OLS layer, maximum TID and
    /// no-APS constraint, if available.
    pub(in crate::access) fn check_aps_presence(
        &self,
        header: VvcNaluHeader,
        inferred: Option<(VvcLayerId, u8, bool)>,
    ) -> VvcCodecResult<bool> {
        if !matches!(
            header.nal_unit_type,
            VvcNaluType::PrefixApsNut | VvcNaluType::SuffixApsNut
        ) {
            return Ok(false);
        }
        let tid = header.temporal_id();
        let excluded = if self.entries.is_none() {
            let Some((layer, max_tid, excluded)) = inferred else {
                return Ok(false);
            };
            if header.nuh_layer_id != layer || tid > max_tid {
                return Ok(false);
            }
            excluded
        } else {
            self.no_aps.as_deref().is_some_and(|masks| {
                masks[usize::from(tid)] & crate::access::layers::bit(header.nuh_layer_id) != 0
            })
        };
        if excluded {
            return Err(VvcCodecError::picture("gci_no_aps_constraint_flag"));
        }
        Ok(true)
    }

    /// D.12.20 requires one OLS exposing the complete set, not merely
    /// an OLS decoding the listed layers as dependencies.
    pub(super) fn outputs_together(&self, layers: u64) -> bool {
        self.entries.as_ref().map_or_else(
            || layers.is_power_of_two(),
            |entries| entries.iter().any(|o| o.outputs & layers == layers),
        )
    }

    pub(in crate::access) fn layers(&self, index: u16) -> Option<u64> {
        self.entries
            .as_ref()?
            .get(usize::from(index))
            .map(|o| o.layers)
    }

    pub(in crate::access) fn check_levels(
        &self,
        index: usize,
        vcl: &level::Witness,
        grids: &level::Grids,
    ) -> VvcCodecResult<level::Required> {
        let Some(entries) = &self.entries else {
            return Ok(level::Required::default());
        };
        let ols = &entries[index];
        ols.level_limits
            .check(vcl, ols.layers, &ols.ordinary, grids)
    }

    /// The inferred single-layer OLS gets its PTL from the active SPS.
    pub(in crate::access) fn picture_limit(
        &self,
        index: usize,
        inferred: PictureLimit,
    ) -> PictureLimit {
        self.entries
            .as_ref()
            .map_or(inferred, |v| v[index].picture_limit)
    }

    /// C.6 needs actual retained VCL for every layer, including reference
    /// layers with zero ordinary sublayers. A delayed GDR at TID 0 alone
    /// cannot witness such a layer. The highest TID actually retained by
    /// picture_profiles is itself a feasible tIdTarget (§7.4.3.3).
    pub(in crate::access) fn layers_observed(&self, index: usize, tid0: u64, refresh: u64) -> bool {
        let ols = &self.entries.as_ref().expect("explicit VPS")[index];
        let witnessed = refresh | (tid0 & ols.ordinary[0]);
        ols.layers & !witnessed == 0
    }

    /// OLSs retaining this PU at their maximum Htid and each applicable
    /// ptl_multilayer_enabled_flag. A layer may have zero ordinary sublayers.
    pub(in crate::access) fn picture_profiles(
        &self,
        layer: crate::VvcLayerId,
        tid: u8,
        immediate: bool,
    ) -> impl Iterator<Item = (usize, bool)> {
        let mask = crate::access::layers::bit(layer);
        (0..self.count()).filter_map(move |i| {
            let Some(entries) = &self.entries else {
                return Some((0, false));
            };
            let ols = &entries[i];
            let kept = if immediate {
                ols.layers
            } else {
                ols.ordinary[usize::from(tid)]
            };
            (kept & mask != 0).then_some((i, ols.multilayer_enabled))
        })
    }

    pub(in crate::access) fn retained_bytes(&self) -> usize {
        self.entries.as_deref().map_or(0, size_of_val)
            + self.hrd.as_deref().map_or(0, VpsHrd::retained_bytes)
            + self
                .no_aps
                .as_ref()
                .map_or(0, |_| size_of::<SublayerMasks>() + 2 * size_of::<usize>())
    }

    pub(in crate::access) fn count(&self) -> usize {
        self.entries.as_deref().map_or(1, <[Ols]>::len)
    }

    fn class(&self, id: u16) -> u16 {
        self.entries
            .as_ref()
            .and_then(|olss| olss.get(usize::from(id)))
            .map_or(id, |o| o.class)
    }

    fn direct(&self, layers: Option<u64>, common_pt: bool) -> Vec<u16> {
        let Some(olss) = self.entries.as_ref() else {
            return vec![0];
        };
        let mut ids = Vec::new();
        for (i, ols) in olss.iter().enumerate() {
            if common_pt || Some(ols.layers) == layers {
                ids.push(i as u16);
            }
        }
        // A bare cross-CVS header survey alone cannot prove which OLSs
        // contain exactly the current CVS layers. Keep the common scope
        // of direct messages distinct from every real VPS index.
        if layers.is_none() {
            ids.push(olss.len() as u16);
        }
        ids
    }
}

// A whole-OLS message follows every part. An individual part follows
// earlier whole-OLS messages and its own history. Keep their unions to
// avoid rescanning the ID map on every whole-OLS message.
#[derive(Default)]
struct Order {
    sequence: du::Sequence,
    all: VvcSeiTiming,
    whole: VvcSeiTiming,
    parts: HashMap<u16, VvcSeiTiming>,
}

impl Order {
    fn observe(&mut self, ids: &[u16], timing: VvcSeiTiming) -> VvcCodecResult<()> {
        if ids.is_empty() {
            self.all.append(timing)?;
            self.whole.merge(timing);
        } else {
            let mut previous = self.whole;
            previous.append(timing)?;
            for &id in ids {
                self.parts.entry(id).or_default().append(timing)?;
            }
            self.all.merge(timing);
        }
        Ok(())
    }
}

// D.2.2 applies the copy limit to the actual DU of an operation point.
// Keep counts per OLS, independently of OLS equivalence for content.
// Identical payload bytes necessarily include the same ue(v) DU index.
#[derive(Default)]
struct DuCopies {
    whole: u8,
    max_part: u8,
    declaration: u32,
    parts: HashMap<u16, (u32, u8)>,
}

impl DuCopies {
    fn observe(&mut self, ids: &[u16]) -> VvcCodecResult<()> {
        if ids.is_empty() {
            self.whole += 1;
        } else {
            self.declaration += 1;
            for &id in ids {
                let (last, count) = self.parts.entry(id).or_default();
                // Repeating an ID within one wrapper does not repeat its
                // payload. DU associations are capped by MAX_AU_TARGETS.
                if *last != self.declaration {
                    *last = self.declaration;
                    *count += 1;
                    self.max_part = self.max_part.max(*count);
                }
            }
        }
        if usize::from(self.whole + self.max_part) > MAX_IDENTICAL {
            return Err(VvcCodecError::picture(
                "more than four identical DUI payloads in a decoding unit",
            ));
        }
        Ok(())
    }
}

pub(super) struct AuTiming<'a> {
    pub(super) map: &'a TimingOls,
    layers: Option<u64>,
    direct: Option<Vec<u16>>,
    common: Option<Vec<u16>>,
    order: HashMap<u16, Order>,
    copies: HashMap<(u16, usize), DuCopies>,
    single: u64,
    prefix: du::Prefix,
    pt: picture::Decoder,
    dui: du::Decoder,
    limits: Option<BpLimits>,
    cvs: Option<&'a mut CvsBuffering>,
    pub(super) selected: Option<crate::access::VvcOperatingPoint>,
    pub(super) signal: crate::access::timing::removal::Signal,
    pub(super) pictures: Option<BpPictures<'a>>,
    pub(super) max_ctbs: u64,
}

impl<'a> AuTiming<'a> {
    pub(super) fn new(map: &'a TimingOls, layers: Option<u64>, single: u64) -> Self {
        Self {
            map,
            layers,
            direct: None,
            common: None,
            order: HashMap::new(),
            copies: HashMap::new(),
            single,
            prefix: du::Prefix::new(),
            pt: picture::Decoder::default(),
            dui: du::Decoder::default(),
            limits: map.video,
            cvs: None,
            pictures: None,
            selected: None,
            signal: Default::default(),
            max_ctbs: u64::MAX,
        }
    }

    pub(super) fn bind(&mut self, cvs: &'a mut CvsBuffering, start: bool, sps: BpLimits) {
        if start {
            cvs.restart();
        }
        if let Some(layers) = self.layers {
            cvs.sli.begin(self.map, layers, start);
        }
        self.cvs = Some(cvs);
        if let Some(video) = &mut self.limits {
            video.include(sps);
        } else {
            self.limits = Some(sps);
        }
    }

    pub(super) fn take_signal(&mut self) -> crate::access::timing::removal::Signal {
        let mut signal = std::mem::take(&mut self.signal);
        // D.4.2. Preserve the assembled picture for inspection. Only a
        // consumer of the selected HRD or output process needs this error.
        // Order::all also includes subpicture PTs. Only evidence bound to
        // this whole picture can satisfy the selected BP.
        if let Some(point) = self.selected
            && self
                .pictures
                .as_ref()
                .is_some_and(BpPictures::has_single_hrd)
            && self
                .cvs
                .as_ref()
                .is_some_and(|c| c.timing.covers_whole(point.ols_index()))
        {
            signal.require_pt();
        }
        signal
    }

    pub(super) fn finish(mut self) -> Result<(), (crate::VvcLayerId, VvcCodecError)> {
        if let Some(pictures) = &self.pictures {
            pictures.require_frame_fields()?;
        }
        if let (Some(cvs), Some(layers), Some(limits)) = (self.cvs, self.layers, self.limits) {
            cvs.sli.finish(&mut subpicture::Scope {
                map: self.map,
                layers,
                limits,
                pictures: self.pictures.as_mut(),
            })?;
        }
        Ok(())
    }

    pub(super) fn vcl(&mut self, h: VvcNaluHeader, delayed_gdr: bool) {
        self.prefix.vcl(h, delayed_gdr);
    }

    pub(super) fn observe(
        &mut self,
        nal_index: usize,
        nal: &VvcNalUnit,
        messages: &VvcSeiMessages,
        same_timing: bool,
        content: &mut Content,
        bytes: &mut Option<Bytes>,
    ) -> VvcCodecResult<Option<VvcTimingContext>> {
        let mut bindings = TimingBindings::default();
        let mut pending = Vec::new();
        for group in messages.timing_groups() {
            let ids = if let Some(ids) = group.ols_indices {
                if group.timing == VvcSeiTiming::default() {
                    continue;
                }
                ids
            } else {
                // §7.4.6.1 gives common PT a wider scope for ordering,
                // but D.2.2 still requires an OLS with every CVS layer.
                let full = self
                    .direct
                    .get_or_insert_with(|| self.map.direct(self.layers, false));
                if full.is_empty() {
                    return Err(VvcCodecError::picture(
                        "no OLS contains exactly the CVS layers for direct timing",
                    ));
                }
                if same_timing && group.timing.has_picture_timing() {
                    self.common
                        .get_or_insert_with(|| self.map.direct(self.layers, true))
                        .as_slice()
                } else {
                    full.as_slice()
                }
            };
            // D.6.2: every list also covers the single subpicture of
            // each proven singleton layer in this OLS.
            let parts = |id| {
                if self
                    .map
                    .layers(id)
                    .is_some_and(|mask| mask & self.single != 0)
                {
                    &[][..]
                } else {
                    group.subpicture_ids
                }
            };
            // Singleton overlap proves ordering above, but a partial BP
            // must not replace other subpictures in a multi-layer OLS.
            let targets = |id| {
                if self
                    .map
                    .layers(id)
                    .or(self.layers)
                    .is_some_and(|mask| mask & !self.single == 0)
                {
                    &[][..]
                } else {
                    group.subpicture_ids
                }
            };
            let work = ids
                .iter()
                .map(|&id| parts(id).len().max(targets(id).len()).max(1))
                .sum();
            content.charge(work)?;
            for &id in ids {
                self.order
                    .entry(id)
                    .or_default()
                    .observe(parts(id), group.timing)?;
            }
            // Charge the first association above even for a DUI-only
            // wrapper. Check each extra child before expanding its targets.
            pending.clear();
            let regular = group.payloads().map(|(h, offset)| Ok((h, offset, None)));
            let duis = group
                .decoding_units()
                .map(|r| r.map(|(h, offset, info)| (h, offset, Some(info))));
            let mut pt = None;
            let mut sli = None;
            for (i, record) in regular.chain(duis).enumerate() {
                let (header, offset, prefix) = record?;
                if i != 0 {
                    content.charge(work)?;
                }
                let data = payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)?;
                if let Some((start, summary)) = group.subpicture_level
                    && start == offset
                {
                    sli = Some((data.clone(), summary));
                }
                let value = content.intern(header.kind, data);
                if let Some(source) = group.picture_timing
                    && source.rbsp_offset() == offset
                {
                    pt = Some((source, value));
                }
                // Interned keys include payloadType and the complete logical
                // bytes. Include every matching copy in this wrapper.
                if self.cvs.is_some() && pt.is_some_and(|(_, v)| v == value) {
                    bindings.record_picture(offset);
                }
                if self.cvs.is_some()
                    && let Some(prefix) = prefix
                {
                    pending.push(du::Pending {
                        prefix,
                        offset,
                        size: header.size,
                        value,
                    });
                }
                for &id in ids {
                    let class = self.map.class(id);
                    let ids = parts(id);
                    let scope = if let Some(prefix) = prefix {
                        let index = prefix.dui_decoding_unit_idx;
                        let ols = self
                            .map
                            .entries
                            .as_ref()
                            .and_then(|m| m.get(usize::from(id)));
                        if let Some(before) = self.prefix.before(ols, nal.header().temporal_id()) {
                            if u64::from(index) >= self.max_ctbs {
                                return Err(VvcCodecError::picture(
                                    "DUI index outside PicSizeInCtbsY",
                                ));
                            }
                            self.order
                                .entry(id)
                                .or_default()
                                .sequence
                                .observe(ids, index, before)?;
                        }
                        self.copies.entry((id, value)).or_default().observe(ids)?;
                        Scope::Du { class, index }
                    } else {
                        Scope::Ols(class)
                    };
                    if !content.agrees(header.kind, scope, ids, value) {
                        return Err(VvcCodecError::picture(
                            "different timing payloads for equivalent OLSs in one AU",
                        ));
                    }
                }
            }
            // D.2.2 has established byte agreement within this group.
            // Invalid optional payloads keep their local diagnostic.
            if let (Some((data, summary)), Some(limits)) = (sli, self.limits) {
                if let (Some(cvs), Some(layers)) = (self.cvs.as_deref_mut(), self.layers) {
                    cvs.sli.observe(
                        &mut subpicture::Scope {
                            map: self.map,
                            layers,
                            limits,
                            pictures: self.pictures.as_mut(),
                        },
                        ids,
                        self.single,
                        data,
                        summary,
                    )?;
                } else if let Some(summary) = summary {
                    // Raw extraction has the VPS, but no trustworthy SPS
                    // activation or cross-AU presence history.
                    for &id in ids {
                        let ols = self
                            .map
                            .entries
                            .as_ref()
                            .and_then(|v| v.get(usize::from(id)));
                        subpicture::check_parameters(limits, ols, summary)?;
                    }
                }
            }
            // Equivalent OLSs have passed the D.2.2 agreement check.
            // A subpicture-only PT is not a clock for the whole picture.
            if let Some(point) = self.selected
                && ids.contains(&point.ols_index())
                && targets(point.ols_index()).is_empty()
            {
                self.signal.note(nal_index, &group, point.highest_tid());
            }
            if let Some(bp) = group.buffering_period {
                if let Some(limits) = self.limits {
                    limits.check(bp)?;
                }
                if self.cvs.is_some() || self.map.hrd.is_some() {
                    let slots = bp.sublayers.len() * bp.sublayers[0].len();
                    // One association per target was charged above.
                    content.charge(work * (slots - 1))?;
                    for &id in ids {
                        // The extraction-only path can verify a bound
                        // multi-layer VPS without retaining any PH state.
                        if let Some(layers) = self.layers {
                            self.map.check_period(
                                bp,
                                id,
                                layers,
                                !group.subpicture_ids.is_empty(),
                                self.pictures.as_mut(),
                            )?;
                        }
                        if let Some(cvs) = self.cvs.as_deref_mut() {
                            cvs.observe(bp, id, parts(id))?;
                        }
                    }
                }
            }
            if let (Some(cvs), Some(layers)) = (self.cvs.as_deref_mut(), self.layers)
                && (group.timing.has_buffering_period() || pt.is_some() || !pending.is_empty())
            {
                let layout = group
                    .buffering_period
                    .map(picture::Layout::try_from)
                    .transpose()?;
                for &id in ids {
                    let Some(limits) =
                        self.map
                            .pt_limits(id, layers, self.max_ctbs, self.pictures.as_mut())
                    else {
                        continue;
                    };
                    let subpics = targets(id);
                    if group.timing.has_buffering_period() {
                        // A malformed BP invalidates only these targets.
                        cvs.timing.set(id, subpics, layout)?;
                    }
                    let reads = usize::from(pt.is_some()) + pending.len();
                    if reads > 0 {
                        cvs.timing
                            .visit(id, subpics, content, reads, |part, current| {
                                bindings.consider(
                                    current.map(|c| c.picture),
                                    current.and_then(|c| c.decoding_unit),
                                );
                                if let Some(layout) = current {
                                    let count = if let Some((source, value)) = pt {
                                        let facts = self.pt.check(
                                            nal,
                                            source,
                                            value,
                                            layout.picture,
                                            limits,
                                        )?;
                                        if part.is_none()
                                            && subpics.is_empty()
                                            && let Some(pictures) = &mut self.pictures
                                        {
                                            if let Some(point) =
                                                self.selected.filter(|p| p.ols_index() == id)
                                                && let Some(first) = point
                                                    .highest_tid()
                                                    .checked_sub(nal.header().temporal_id())
                                            {
                                                self.signal.bind(
                                                    (nal_index, source.rbsp_offset()),
                                                    layout.nal_hrd,
                                                    facts.removal_minus1,
                                                    facts.output_delay,
                                                    facts
                                                        .lower
                                                        .get(usize::from(first)..)
                                                        .unwrap_or_default(),
                                                );
                                            }
                                            pictures.picture_period(id, facts.periods_minus1);
                                        }
                                        facts.count
                                    } else {
                                        None
                                    };
                                    self.dui.check(
                                        du::Scope {
                                            ols: id,
                                            part,
                                            layout,
                                            max_dus: limits.max_dus,
                                        },
                                        count,
                                        &pending,
                                        bytes.as_deref().expect("timing payload"),
                                        nal.header().temporal_id(),
                                    )?;
                                }
                                Ok(())
                            })?;
                    }
                }
            }
            bindings.end_group(pending.iter().map(|du| du.offset));
        }
        Ok(bindings.finish())
    }
}

#[test]
fn a_subpicture_pt_does_not_cover_the_selected_whole_picture() {
    use crate::{VvcAccessUnitAssembler, VvcAnnexB, VvcSyntax, access::VvcOperatingPoint};
    use wire_codec::WireDecode;

    // Reuse the active whole-picture BP and PT layout from the first VTM AU.
    let annex =
        VvcAnnexB::decode_exact(&include_bytes!("../../../../tests/vtm-hrd-low-delay.vvc")[..])
            .unwrap();
    let mut reader = VvcAccessUnitAssembler::default();
    let mut pictures = 0;
    for unit in annex.units() {
        if reader.push(unit.nal.clone(), ()).unwrap().is_some() {
            pictures += 1;
        }
        if pictures == 1 && reader.picture.as_ref().is_some_and(|p| p.complete()) {
            break;
        }
    }
    let picture = reader.take_picture().unwrap();
    // Apply that layout to subpicture 0 alone, then to the complete OLS.
    let map = picture.config.operating_points().timing_ols();
    for (prefix, missing) in [(vec![133, 7, 0xfa, 0x60], true), (vec![], false)] {
        let mut bytes = prefix;
        bytes.extend([1, 3, 0, 0, 8, 0x80]);
        let nal = VvcNalUnit::try_new(VvcNaluHeader::new(VvcNaluType::PrefixSeiNut), bytes.into())
            .unwrap();
        let VvcSyntax::Sei(messages) = nal.syntax() else {
            panic!()
        };
        let mut au = AuTiming::new(map, Some(1), 0);
        au.bind(
            &mut reader.buffering,
            false,
            BpLimits::sequence(picture.config.sequence()),
        );
        au.selected = Some(VvcOperatingPoint::try_new(0, 0).unwrap());
        au.pictures = Some(BpPictures::single(&picture));
        au.observe(0, &nal, messages, false, &mut Content::default(), &mut None)
            .unwrap();
        assert!(au.order[&0].all.has_picture_timing());
        let mut required = au.signal.clone();
        required.require_pt();
        assert_eq!(au.signal != required, missing);
        assert_eq!(au.take_signal(), required);
    }
}
