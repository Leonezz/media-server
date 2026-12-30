//! Single-layer VPS → SPS → PPS binding and bounded parameter-set snapshots.
use std::{fmt, mem::size_of, sync::Arc};

use super::{
    VvcAdaptationParameters, VvcApsData, VvcGeneralTimingHrd, VvcPictureParameters,
    VvcSequenceHeader, VvcVideoParameters, layers::LayerRules, operating_point::OperatingPoints,
};
use crate::{
    VvcApsType, VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit,
    VvcNaluHeader, VvcNaluType, VvcProfileTierLevel, VvcSyntax,
};
use wire_codec::{ByteReader, WireCodecError, WireInspect, WireInspectWith};

// Local budget for all distinct ID slots combined. The slots themselves are
// bounded by the H.266 ID spaces, independently of the number of replacements.
const MAX_PARAMETER_BYTES: usize = 4 * 1024 * 1024;

// §§7.4.2.2 (Note 1), 7.4.3.3. The VPS identifier is global and
// nuh_layer_id is unconstrained. Keep the complete latest NAL for
// provenance and serialization, but compare only its coded content here.
pub(super) fn same_vps_content(a: Option<&VvcNalUnit>, b: Option<&VvcNalUnit>) -> bool {
    a.map(VvcNalUnit::payload) == b.map(VvcNalUnit::payload)
}

pub(super) fn allocation<T>(data: &Vec<T>) -> usize {
    data.capacity().saturating_mul(size_of::<T>())
}

fn profile_bytes(ptl: &VvcProfileTierLevel) -> usize {
    allocation(&ptl.ptl_reserved_zero_bit)
        + allocation(&ptl.sublayer_level_idc)
        + allocation(&ptl.general_sub_profile_idc)
        + ptl
            .constraints
            .as_ref()
            .map_or(0, |v| allocation(&v.gci_reserved_bit))
}

pub(super) fn nal_bytes(nal: &VvcNalUnit) -> usize {
    nal.payload().len()
        + match nal.syntax() {
            VvcSyntax::Sei(messages) => {
                size_of_val(messages.as_ref()) + messages.retained_heap_bytes()
            }
            VvcSyntax::Sps(s) => s
                .profile_tier_level
                .as_deref()
                .map_or(0, |v| size_of_val(v) + profile_bytes(v)),
            VvcSyntax::Dci(d) => {
                allocation(&d.profile_tier_levels)
                    + d.profile_tier_levels
                        .iter()
                        .map(profile_bytes)
                        .sum::<usize>()
            }
            _ => 0,
        }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Vps(u8),
    Sps(u8),
    Pps(u8),
    Aps(VvcApsType, u8),
}

impl Slot {
    pub(super) fn of(nal: &VvcNalUnit) -> VvcCodecResult<Self> {
        match nal.syntax() {
            VvcSyntax::Vps(v) => Ok(Self::Vps(v.vps_video_parameter_set_id)),
            VvcSyntax::Sps(s) => Ok(Self::Sps(s.sps_seq_parameter_set_id)),
            VvcSyntax::Pps(p) => Ok(Self::Pps(p.pps_pic_parameter_set_id)),
            VvcSyntax::Aps(a) if !matches!(a.aps_params_type, VvcApsType::Reserved(_)) => Ok(
                Self::Aps(a.aps_params_type, a.aps_adaptation_parameter_set_id),
            ),
            VvcSyntax::Aps(_) => Err(VvcCodecError::unsupported("reserved APS type")),
            _ => Err(VvcCodecError::picture("expected a parameter set")),
        }
    }

    fn missing(self) -> VvcCodecError {
        let (kind, id) = match self {
            Self::Vps(id) => ("VPS", id),
            Self::Sps(id) => ("SPS", id),
            Self::Pps(id) => ("PPS", id),
            Self::Aps(VvcApsType::Alf, id) => ("ALF APS", id),
            Self::Aps(VvcApsType::Lmcs, id) => ("LMCS APS", id),
            Self::Aps(VvcApsType::Scaling, id) => ("scaling list APS", id),
            Self::Aps(VvcApsType::Reserved(_), id) => ("reserved APS", id),
        };
        VvcCodecError::MissingParameterSet { kind, id }
    }
}

// §§7.4.3.3–4. All layers share the four-bit VPS and SPS ID spaces, including SPSs
// never activated by a PH. Record the result of the existing slot comparison
// before replacing its bytes. The following VCL may start a new CVS.
#[derive(Clone, Copy, Default)]
pub(super) struct ProfileUpdates {
    received_sps: u16,
    pub(super) changed_sps: u16,
    pub(super) changed_vps: u16,
}

impl ProfileUpdates {
    pub(super) fn check_sps<T>(
        self,
        seen_in_cvs: &mut u16,
        units: &[(VvcNalUnit, T)],
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<()> {
        let conflicts = self.changed_sps & *seen_in_cvs;
        if conflicts != 0 {
            // Only a failure has to revisit the source tags. Report the
            // first offending NAL in delivery order, not the lowest ID.
            let (_, tag) = units
                .iter()
                .find(|(n, _)| {
                    matches!(n.syntax(), VvcSyntax::Sps(s)
                        if conflicts & (1 << s.sps_seq_parameter_set_id) != 0)
                })
                .expect("SPS update belongs to this PU");
            at(tag);
            return Err(VvcCodecError::picture("conflicting SPS in one CVS"));
        }
        *seen_in_cvs |= self.received_sps;
        Ok(())
    }
}

// §7.4.6.1 compares the general syntax across the entire bitstream,
// including parameter sets never selected by a picture. The CPB count
// is encoded here but represented by each enabled table's length.
// Per-OLS schedules and sublayer timing need not be identical.
#[derive(Clone, Default)]
pub(super) struct BitstreamHrd(Option<(VvcGeneralTimingHrd, usize)>);

impl BitstreamHrd {
    pub(super) fn from_config(config: &VvcConfig) -> Self {
        Self(
            config
                .hrd_signal()
                .map(|(syntax, count)| (syntax.clone(), count)),
        )
    }

    pub(super) fn common_picture_timing(&self) -> bool {
        self.0
            .as_ref()
            .and_then(|(g, _)| g.general_same_pic_timing_in_all_ols_flag)
            == Some(true)
    }

    pub(super) fn include(
        &mut self,
        signal: Option<(&VvcGeneralTimingHrd, usize)>,
    ) -> VvcCodecResult<()> {
        if let Some((general, count)) = signal {
            let (old, len) = self.0.get_or_insert_with(|| (general.clone(), count));
            if old != general || *len != count {
                return Err(VvcCodecError::picture(
                    "inconsistent general HRD parameters in bitstream",
                ));
            }
        }
        Ok(())
    }
}

impl VvcSequenceHeader {
    pub(super) fn hrd_signal(&self) -> Option<(&VvcGeneralTimingHrd, usize)> {
        let h = self.timing_hrd.as_ref()?;
        Some((&h.general, h.sublayers[0].schedule_count()))
    }
}

impl VvcVideoParameters {
    pub(super) fn hrd_signal(&self) -> Option<(&VvcGeneralTimingHrd, usize)> {
        let g = self.general_timing_hrd.as_ref()?;
        Some((g, self.timing_parameters[0].sublayers[0].schedule_count()))
    }
}

#[derive(Clone, Default)]
pub(super) struct ParameterSets {
    slots: Vec<(Slot, VvcNalUnit)>,
    seen_in_picture: Vec<(Slot, VvcNaluType)>,
    pub(super) profile_updates: ProfileUpdates,
    bytes: usize,
    active: Option<VvcConfig>,
}

impl ParameterSets {
    pub(super) fn from_config(config: VvcConfig) -> Self {
        let mut sets = Self::default();
        for nal in config
            .vps()
            .into_iter()
            .chain([config.sps(), config.pps()])
            .chain(config.aps())
        {
            // The immutable snapshot is already validated and budgeted.
            sets.bytes += nal.encoded_len();
            sets.slots
                .push((Slot::of(nal).expect("validated parameter set"), nal.clone()));
        }
        sets.active = Some(config);
        sets
    }

    pub(super) fn next_picture(&mut self) {
        self.seen_in_picture.clear();
        self.profile_updates = ProfileUpdates::default();
    }

    pub(super) fn contains(&self, slot: Slot) -> bool {
        self.slots.iter().any(|(key, _)| *key == slot)
    }

    pub(super) fn insert_signalled(
        &mut self,
        nal: &VvcNalUnit,
        hrd: &mut BitstreamHrd,
    ) -> VvcCodecResult<()> {
        self.insert(nal)?;
        // The active sets have already been checked. External snapshots
        // remain provisional until activation or actual in-band receipt.
        if self
            .active
            .as_ref()
            .is_some_and(|c| c.sps() == nal || c.vps() == Some(nal))
        {
            return Ok(());
        }
        match nal.syntax() {
            VvcSyntax::Vps(_) => hrd.include(
                VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                    nal.payload().clone(),
                ))?
                .hrd_signal(),
            ),
            VvcSyntax::Sps(_) => hrd.include(
                VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(nal.payload().clone()))?
                    .hrd_signal(),
            ),
            _ => Ok(()),
        }
    }

    pub(super) fn insert(&mut self, nal: &VvcNalUnit) -> VvcCodecResult<()> {
        let slot = Slot::of(nal)?;
        // §§7.4.3.3–6: repeated sets must agree within a PU. A suffix
        // APS may replace a prefix APS with the same type and ID for future PUs.
        let key = (slot, nal.header().nal_unit_type);
        let repeated = self.seen_in_picture.contains(&key);
        if !repeated {
            self.seen_in_picture.push(key);
        }
        if let Slot::Sps(id) = slot {
            self.profile_updates.received_sps |= 1 << id;
        }
        let prior = self.slots.iter_mut().find(|(key, _)| *key == slot);
        if let Some((_, existing)) = &prior {
            if existing == nal {
                return Ok(());
            }
            let same_vps =
                matches!(slot, Slot::Vps(_)) && same_vps_content(Some(existing), Some(nal));
            if repeated && !same_vps {
                return Err(VvcCodecError::picture(
                    "conflicting parameter sets in one picture",
                ));
            }
            match slot {
                Slot::Sps(id) => self.profile_updates.changed_sps |= 1 << id,
                Slot::Vps(id) if !same_vps => self.profile_updates.changed_vps |= 1 << id,
                _ => {}
            }
        }
        let bytes =
            self.bytes - prior.as_ref().map_or(0, |(_, n)| n.encoded_len()) + nal.encoded_len();
        check_budget(bytes)?;
        let copy = nal.detached();
        if let Some((_, existing)) = prior {
            *existing = copy;
        } else {
            self.slots.push((slot, copy));
        }
        self.bytes = bytes;
        self.active = None;
        Ok(())
    }

    pub(super) fn get(&self, slot: Slot) -> VvcCodecResult<&VvcNalUnit> {
        self.slots
            .iter()
            .find(|(key, _)| *key == slot)
            .map(|(_, nal)| nal)
            .ok_or_else(|| slot.missing())
    }

    pub(super) fn picture_sets(&self, id: u8) -> VvcCodecResult<(&VvcNalUnit, &VvcNalUnit)> {
        let pps = self.get(Slot::Pps(id))?;
        let VvcSyntax::Pps(p) = pps.syntax() else {
            unreachable!()
        };
        let sps = self.get(Slot::Sps(p.pps_seq_parameter_set_id))?;
        Ok((pps, sps))
    }

    pub(super) fn activate(&mut self, id: u8) -> VvcCodecResult<VvcConfig> {
        self.activate_for(id, None)
    }

    pub(super) fn activate_for(
        &mut self,
        id: u8,
        layer: Option<VvcLayerId>,
    ) -> VvcCodecResult<VvcConfig> {
        if let Some(active) = &self.active
            && active.pps().parameter_set_id() == Some(id)
            && layer.map_or_else(
                || active.operating_points().has_single_layer_ols(),
                |id| active.layer_id() == id,
            )
        {
            return Ok(active.clone());
        }
        let (pps, sps) = self.picture_sets(id)?;
        let VvcSyntax::Sps(s) = sps.syntax() else {
            unreachable!()
        };
        let vps = (s.sps_video_parameter_set_id != 0)
            .then(|| self.get(Slot::Vps(s.sps_video_parameter_set_id)).cloned())
            .transpose()?;
        let mut aps: Vec<_> = self
            .slots
            .iter()
            .filter(|(slot, _)| matches!(slot, Slot::Aps(..)))
            .map(|(_, nal)| nal.clone())
            .collect();
        // A snapshot represents slots, independent of the order they arrived.
        aps.sort_unstable_by_key(|nal| match nal.syntax() {
            VvcSyntax::Aps(a) => (a.aps_params_type, a.aps_adaptation_parameter_set_id),
            _ => unreachable!(),
        });
        let config = VvcConfig::bind(vps, sps.clone(), pps.clone(), aps, layer)?;
        self.active = Some(config.clone());
        Ok(config)
    }
}

pub(super) fn check_budget(value: usize) -> VvcCodecResult<()> {
    if value > MAX_PARAMETER_BYTES {
        return Err(WireCodecError::LengthOverflow {
            value,
            max: MAX_PARAMETER_BYTES,
        }
        .into());
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    Luma,
    Chroma,
    Cb,
    Cr,
}

#[derive(PartialEq, Eq)]
enum ApsSummary {
    Alf {
        luma: bool,
        chroma: bool,
        cb: bool,
        cr: bool,
    },
    Lmcs(Result<(), &'static str>),
    Scaling,
}

impl ApsSummary {
    fn parse(nal: &VvcNalUnit, bit_depth: u8) -> VvcCodecResult<Self> {
        let aps = VvcAdaptationParameters::decode_wire(&mut ByteReader::from_bytes(
            nal.payload().clone(),
        ))?;
        Ok(match aps.data {
            VvcApsData::Alf(a) => Self::Alf {
                luma: a.alf_luma_filter_signal_flag,
                chroma: a.alf_chroma_filter_signal_flag == Some(true),
                cb: a.alf_cc_cb_filter_signal_flag == Some(true),
                cr: a.alf_cc_cr_filter_signal_flag == Some(true),
            },
            VvcApsData::Lmcs(l) => Self::Lmcs(l.check_depth(bit_depth)),
            VvcApsData::Scaling(_) => Self::Scaling,
        })
    }
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    layer: LayerRules,
    constraints: super::constraints::BoundConstraints,
    vps: Option<VvcNalUnit>,
    sps: VvcNalUnit,
    pps: VvcNalUnit,
    aps: Vec<VvcNalUnit>,
    aps_info: Vec<ApsSummary>,
    sequence: VvcSequenceHeader,
    points: OperatingPoints,
    picture: VvcPictureParameters,
    width: u32,
    height: u32,
}

/// Immutable, single-layer parameter sets in force at the start of a picture.
/// An absent VPS is permitted only for the inferred VPS (SPS references ID 0).
#[derive(Clone, PartialEq, Eq)]
pub struct VvcConfig(Arc<Snapshot>);

impl fmt::Debug for VvcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcConfig")
            .field("layer_id", &self.layer_id())
            .field("width", &self.width())
            .field("height", &self.height())
            .field("sps_id", &self.sps().parameter_set_id())
            .field("pps_id", &self.pps().parameter_set_id())
            .field("aps_count", &self.aps().len())
            .finish_non_exhaustive()
    }
}

impl VvcConfig {
    /// Whether pictures can continue on the same VPS/SPS/PPS. Updated APS
    /// slots can be announced in band without starting a new coded sequence.
    /// Use full equality when choosing which parameter bytes to send.
    pub fn same_base_sets(&self, other: &Self) -> bool {
        same_vps_content(self.vps(), other.vps())
            && self.layer_id() == other.layer_id()
            && self.sps() == other.sps()
            && self.pps() == other.pps()
    }

    /// Maximum combined encoded size of selected parameter sets, including
    /// NAL headers. Enforce this budget while collecting fragmented records.
    pub const MAX_PARAMETER_BYTES: usize = MAX_PARAMETER_BYTES;

    /// Restore a single active snapshot. Unlike an assembler's history this
    /// must contain exactly the selected VPS (if any), SPS, PPS and APS slots.
    pub fn try_from_active_parameter_sets<'a>(
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
    ) -> VvcCodecResult<Self> {
        Self::restore(nals, None)
    }

    /// Restore an exact PU snapshot for inspection. In a multi-layer OLS,
    /// lower layers may supply parameter sets, so the picture layer is
    /// determined by its VCL header rather than the SPS or PPS.
    pub fn try_from_active_parameter_sets_in_layer<'a>(
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
        layer: VvcLayerId,
    ) -> VvcCodecResult<Self> {
        if layer.is_reserved() {
            return Err(VvcCodecError::picture(
                "reserved layer cannot activate parameter sets",
            ));
        }
        Self::restore(nals, Some(layer))
    }

    fn restore<'a>(
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
        layer: Option<VvcLayerId>,
    ) -> VvcCodecResult<Self> {
        let mut sets = ParameterSets::default();
        let mut pps = None;
        for nal in nals {
            let slot = Slot::of(nal)?;
            if sets.contains(slot) {
                return Err(VvcCodecError::picture("duplicate active parameter slot"));
            }
            if let Slot::Pps(id) = slot {
                pps = Some(id);
            }
            sets.insert(nal)?;
        }
        let active = sets.activate_for(
            pps.ok_or_else(|| VvcCodecError::picture("active PPS missing"))?,
            layer,
        )?;
        if sets.slots.len() != 2 + usize::from(active.vps().is_some()) + active.aps().len() {
            return Err(VvcCodecError::picture(
                "unrelated parameter set in active snapshot",
            ));
        }
        Ok(active)
    }

    pub fn try_new(
        vps: Option<VvcNalUnit>,
        sps: VvcNalUnit,
        pps: VvcNalUnit,
    ) -> VvcCodecResult<Self> {
        check_budget(
            vps.as_ref().map_or(0, VvcNalUnit::encoded_len) + sps.encoded_len() + pps.encoded_len(),
        )?;
        Self::bind(
            vps.as_ref().map(VvcNalUnit::detached),
            sps.detached(),
            pps.detached(),
            Vec::new(),
            None,
        )
    }

    fn bind(
        vps: Option<VvcNalUnit>,
        sps: VvcNalUnit,
        pps: VvcNalUnit,
        mut aps: Vec<VvcNalUnit>,
        target: Option<VvcLayerId>,
    ) -> VvcCodecResult<Self> {
        let (VvcSyntax::Sps(s), VvcSyntax::Pps(p)) = (sps.syntax(), pps.syntax()) else {
            return Err(VvcCodecError::picture(
                "configuration requires an SPS and a PPS",
            ));
        };
        let layer = target.unwrap_or(sps.header().nuh_layer_id);
        if p.pps_seq_parameter_set_id != s.sps_seq_parameter_set_id {
            return Err(VvcCodecError::picture("PPS references a different SPS"));
        }
        match (
            s.sps_video_parameter_set_id,
            vps.as_ref().map(VvcNalUnit::syntax),
        ) {
            (0, None) => (),
            (id, None) => return Err(Slot::Vps(id).missing()),
            (id, Some(VvcSyntax::Vps(v))) if id == v.vps_video_parameter_set_id => (),
            _ => return Err(VvcCodecError::picture("SPS references a different VPS")),
        }
        let sequence =
            VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(sps.payload().clone()))?;
        let depth_minus8 = sequence
            .prefix
            .sample_format
            .expect("bound SPS")
            .sps_bitdepth_minus8;
        let (points, layer) = if let Some(vps) = &vps {
            let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                vps.payload().clone(),
            ))?;
            if let (Some(v), Some(s)) = (video.hrd_signal(), sequence.hrd_signal())
                && v != s
            {
                return Err(VvcCodecError::picture(
                    "conflicting VPS and SPS general HRD parameters",
                ));
            }
            let binding = video.layer_binding(layer)?;
            binding.check_sps(&video.profiles, &sequence.prefix, depth_minus8)?;
            (OperatingPoints::bind(&video, layer)?, binding.rules)
        } else {
            (
                OperatingPoints::Implicit(s.sps_max_sublayers_minus1),
                LayerRules::single(layer),
            )
        };
        layer.validate(
            sps.header().nuh_layer_id,
            pps.header().nuh_layer_id,
            sequence.sps_inter_layer_prediction_enabled_flag == Some(true),
        )?;
        if sequence.sps_field_seq_flag {
            layer.check_field_sps(s)?;
        }
        if target.is_none() && !points.has_single_layer_ols() {
            return Err(VvcCodecError::unsupported(
                "layer has no independent output layer set",
            ));
        }
        if target.is_some() {
            aps.retain(|a| layer.allows_aps(a.header().nuh_layer_id, a.header().temporal_id()));
        } else if aps.iter().any(|a| a.header().nuh_layer_id != layer.id) {
            return Err(VvcCodecError::unsupported("cross-layer parameter sets"));
        }
        let aps_info = aps
            .iter()
            .map(|nal| ApsSummary::parse(nal, depth_minus8 + 8))
            .collect::<VvcCodecResult<_>>()?;
        let picture = VvcPictureParameters::decode_wire_with(
            &mut ByteReader::from_bytes(pps.payload().clone()),
            &sequence,
        )?;
        if pps.header().temporal_id() > s.sps_max_sublayers_minus1 {
            return Err(VvcCodecError::picture("PPS exceeds SPS temporal limit"));
        }
        let (width, height) =
            p.cropped_size(s.sps_chroma_format_idc, picture.conformance_offsets(s));
        Ok(Self(Arc::new(Snapshot {
            layer,
            constraints: super::constraints::BoundConstraints::new(&sequence, Some(&picture)),
            vps,
            sps,
            pps,
            aps,
            aps_info,
            sequence,
            points,
            picture,
            width,
            height,
        })))
    }

    pub fn vps(&self) -> Option<&VvcNalUnit> {
        self.0.vps.as_ref()
    }
    pub fn sps(&self) -> &VvcNalUnit {
        &self.0.sps
    }
    pub fn pps(&self) -> &VvcNalUnit {
        &self.0.pps
    }
    /// Available adaptation parameter sets, keyed by both type and identifier.
    pub fn aps(&self) -> &[VvcNalUnit] {
        &self.0.aps
    }
    pub fn sequence(&self) -> &VvcSequenceHeader {
        &self.0.sequence
    }
    pub(crate) fn poc_modulus(&self) -> i32 {
        super::picture::OrderSyntax::new(self.sequence()).modulus()
    }
    pub(super) fn operating_points(&self) -> &OperatingPoints {
        &self.0.points
    }
    pub fn picture(&self) -> &VvcPictureParameters {
        &self.0.picture
    }
    pub fn layer_id(&self) -> VvcLayerId {
        self.0.layer.id
    }
    pub fn is_independent_layer(&self) -> bool {
        self.0.layer.independent()
    }
    pub(super) fn constraints(&self, tid: u8, immediate: bool) -> super::constraints::Constraints {
        self.0.constraints.for_picture(
            &self.0.layer,
            tid,
            immediate,
            self.0.picture.prefix.pps_mixed_nalu_types_in_pic_flag,
        )
    }

    pub(super) fn check_selected_level(&self, htid: u8, external: bool) -> VvcCodecResult<()> {
        // With a VPS the actual sublayers are checked at their VCL.
        if self.vps().is_none() {
            self.0.constraints.check_selected_level(htid, external)?;
        }
        Ok(())
    }

    pub(super) fn dci_evidence(
        &self,
        immediate: bool,
        tid: u8,
    ) -> super::constraints::dci::Evidence {
        self.0.constraints.evidence(tid).picture(
            self.0.layer.all_independent,
            self.0.picture.prefix.pps_mixed_nalu_types_in_pic_flag,
            Some(immediate),
        )
    }

    pub(super) fn inferred_picture_limit(&self) -> super::constraints::PictureLimit {
        super::constraints::PictureLimit::for_profile(
            self.sequence().prefix.profile_tier_level.as_deref(),
        )
    }

    pub(super) fn inferred_aps_scope(&self) -> (VvcLayerId, u8, bool) {
        (
            self.layer_id(),
            self.sequence().prefix.sps_max_sublayers_minus1,
            self.0.constraints.single.no_aps,
        )
    }

    pub(super) fn check_field_picture(&self, tid: u8, immediate: bool) -> VvcCodecResult<()> {
        self.0.layer.check_field_picture(tid, immediate)
    }
    pub fn direct_reference(&self, index: u8) -> Option<super::VvcDirectReference> {
        self.0.layer.direct.get(usize::from(index)).copied()
    }
    pub(super) fn max_ilrp_idx(&self) -> Option<u8> {
        (self.sequence().sps_inter_layer_prediction_enabled_flag == Some(true))
            .then(|| (self.0.layer.direct.len() - 1) as u8)
    }
    /// Visible width in luma samples after conformance cropping.
    pub fn width(&self) -> u32 {
        self.0.width
    }
    /// Visible height in luma samples after conformance cropping.
    pub fn height(&self) -> u32 {
        self.0.height
    }

    /// §§7.4.2.2 and 7.4.3.8. A standalone PH has the temporal ID of its
    /// picture. Only an independent layer forbids STSA at TemporalId 0.
    pub(super) fn validate_picture_nal(&self, header: VvcNaluHeader) -> VvcCodecResult<()> {
        if header.nuh_layer_id != self.layer_id() {
            return Err(VvcCodecError::unsupported(
                "picture and parameter sets in different layers",
            ));
        }
        let tid = header.temporal_id();
        if self.is_independent_layer() && header.nal_unit_type == VvcNaluType::StsaNut && tid == 0 {
            return Err(VvcCodecError::picture("STSA in the base temporal sublayer"));
        }
        if tid > self.sequence().prefix.sps_max_sublayers_minus1
            || tid < self.pps().header().temporal_id()
        {
            return Err(VvcCodecError::picture(
                "picture temporal ID disagrees with configuration",
            ));
        }
        Ok(())
    }

    pub(super) fn require_aps(
        &self,
        kind: VvcApsType,
        id: u8,
        tid: u8,
        filter: Option<Filter>,
    ) -> VvcCodecResult<()> {
        let slot = Slot::Aps(kind, id);
        let (nal, info) = self
            .aps()
            .iter()
            .zip(&self.0.aps_info)
            .find(|(a, _)| Slot::of(a).ok() == Some(slot))
            .ok_or_else(|| slot.missing())?;
        if nal.header().temporal_id() > tid {
            return Err(VvcCodecError::picture(
                "APS has a higher temporal ID than its picture",
            ));
        }
        let sps = self.sequence();
        if sps.prefix.sps_chroma_format_idc == VvcChromaFormat::Monochrome
            && matches!(nal.syntax(), VvcSyntax::Aps(a) if a.aps_chroma_present_flag)
        {
            return Err(VvcCodecError::picture(
                "chroma APS referenced by monochrome picture",
            ));
        }
        match info {
            ApsSummary::Alf {
                luma,
                chroma,
                cb,
                cr,
            } => {
                if (*cb || *cr) && sps.sps_ccalf_enabled_flag != Some(true) {
                    return Err(VvcCodecError::picture(
                        "cross-component ALF disabled by SPS",
                    ));
                }
                if !match filter {
                    Some(Filter::Luma) => *luma,
                    Some(Filter::Chroma) => *chroma,
                    Some(Filter::Cb) => *cb,
                    Some(Filter::Cr) => *cr,
                    None => false,
                } {
                    return Err(VvcCodecError::picture(
                        "ALF APS lacks the referenced filter",
                    ));
                }
            }
            ApsSummary::Lmcs(check) => check.map_err(VvcCodecError::picture)?,
            ApsSummary::Scaling
                if sps.prefix.sps_chroma_format_idc != VvcChromaFormat::Monochrome
                    && matches!(nal.syntax(), VvcSyntax::Aps(a) if !a.aps_chroma_present_flag) =>
            {
                return Err(VvcCodecError::picture(
                    "scaling list APS lacks the required chroma matrices",
                ));
            }
            ApsSummary::Scaling => (),
        }
        Ok(())
    }

    /// Charge the complete shared snapshot once per owner, excluding the
    /// VvcConfig handle itself. No dependency on a previous access unit.
    pub fn retained_heap_bytes(&self) -> usize {
        let s = self.sequence();
        let mut bytes = size_of::<Snapshot>()
            + size_of_val(self.0.layer.direct.as_ref())
            + self.0.layer.multilayer_limits.retained_bytes()
            + 2 * size_of::<usize>()
            + allocation(&self.0.aps)
            + allocation(&self.0.aps_info)
            + self.0.points.retained_bytes()
            + self
                .vps()
                .into_iter()
                .chain([self.sps(), self.pps()])
                .chain(self.aps())
                .map(nal_bytes)
                .sum::<usize>()
            + s.prefix
                .profile_tier_level
                .as_deref()
                .map_or(0, |v| size_of_val(v) + profile_bytes(v))
            + s.timing_hrd.as_ref().map_or(0, |h| h.retained_heap_bytes())
            + allocation(&s.dpb_parameters)
            + allocation(&s.sps_extra_ph_bit_present_flag)
            + allocation(&s.sps_extra_sh_bit_present_flag)
            + s.subpictures.as_ref().map_or(0, |layout| {
                allocation(&layout.regions) + allocation(&layout.sps_subpic_id)
            })
            + allocation(&self.picture().pps_subpic_id)
            + allocation(&self.picture().subpicture_slices)
            + allocation(&s.ladf_intervals)
            + allocation(&self.picture().pps_cb_qp_offset_list)
            + allocation(&self.picture().pps_cr_qp_offset_list)
            + allocation(&self.picture().pps_joint_cbcr_qp_offset_list)
            + allocation(&s.sps_virtual_boundary_pos_x_minus1)
            + allocation(&s.sps_virtual_boundary_pos_y_minus1)
            + allocation(&s.chroma_qp_tables)
            + allocation(&s.ref_pic_lists);
        for t in &s.chroma_qp_tables {
            bytes +=
                allocation(&t.sps_delta_qp_in_val_minus1) + allocation(&t.sps_delta_qp_diff_val);
        }
        for lists in &s.ref_pic_lists {
            bytes += allocation(lists);
            for list in lists {
                bytes += allocation(&list.entries);
            }
        }
        if let Some(g) = &self.picture().grid {
            bytes += allocation(&g.pps_tile_column_width_minus1)
                + allocation(&g.pps_tile_row_height_minus1)
                + allocation(&g.pps_slice_width_in_tiles_minus1)
                + allocation(&g.pps_slice_height_in_tiles_minus1)
                + allocation(&g.pps_exp_slice_height_in_ctus_minus1)
                + g.pps_exp_slice_height_in_ctus_minus1
                    .iter()
                    .map(allocation)
                    .sum::<usize>()
                + allocation(&g.pps_tile_idx_delta_val)
                + allocation(&g.row_heights)
                + allocation(&g.rectangles);
        }
        bytes
    }
}
