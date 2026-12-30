//! H.266 V4 §§7.4.3.2–4 and 8.1.1. An OLS index is neither a VPS
//! layer index nor a nuh_layer_id.
use super::{VvcConfig, VvcGeneralTimingHrd, VvcVideoParameters, assembler::TimingOls};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluType, VvcSyntax,
    params::MAX_TEMPORAL_ID,
};
use bytes::Bytes;
use std::cmp::Reverse;

// vps_num_output_layer_sets_minus2 is u(8) in explicit mode.
pub(crate) const MAX_OLS_INDEX: u16 = u8::MAX as u16 + 1;

/// Selected OLS and temporal limit. OPI distinguishes an IRAP / immediate
/// GDR-only stream from an ordinary stream restricted to TemporalId 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcOperatingPoint {
    ols_index: u16,
    htid_plus1: u8,
}

impl VvcOperatingPoint {
    /// External selection. The active VPS and SPS further constrain both values.
    pub fn try_new(ols_index: u16, highest_tid: u8) -> VvcCodecResult<Self> {
        if ols_index > MAX_OLS_INDEX || highest_tid > MAX_TEMPORAL_ID {
            return Err(VvcCodecError::picture("operating point out of range"));
        }
        Ok(Self {
            ols_index,
            htid_plus1: highest_tid + 1,
        })
    }

    pub fn ols_index(self) -> u16 {
        self.ols_index
    }

    pub fn highest_tid(self) -> u8 {
        self.htid_plus1.saturating_sub(1)
    }

    /// Zero retains the stronger picture restrictions of opi_htid_plus1 == 0.
    pub fn htid_plus1(self) -> u8 {
        self.htid_plus1
    }

    fn checked(self, limit: u8) -> VvcCodecResult<Self> {
        if self.highest_tid() > limit {
            return Err(VvcCodecError::picture(
                "Htid exceeds the selected OLS temporal limit",
            ));
        }
        Ok(self)
    }
}

/// In-band signalling needed by a single-layer receiver without the source's
/// external selection. Keep a separate history for each output bitstream.
#[derive(Clone, Debug, Default)]
pub struct VvcOpiHistory {
    selected: Option<VvcOperatingPoint>,
    policy: OpiPolicy,
    segment_start: bool,
}

#[derive(Clone, Debug, Default)]
enum OpiPolicy {
    #[default]
    Start,
    Unsent,
    Sent {
        nal: std::sync::Arc<VvcNalUnit>,
        completion: Option<VvcOperatingPoint>,
        // Completion can map different source declarations to identical
        // bytes. Check the original fields as well as the emitted payload.
        declared: Option<crate::VvcOpi>,
    },
}

impl VvcOpiHistory {
    /// The next AU can be read without the earlier part of this bitstream.
    /// This does not start a new CVS for a continuous receiver.
    pub fn start_segment(&mut self) {
        self.segment_start = true;
    }

    /// §§7.4.3.2 and 8.1.1. A late OPI can lift a previous CVS's
    /// immediate-refresh restriction for this entire CVS. Until then,
    /// leave an inherited zero implicit. When signalling Htid for a new
    /// reader, use Htid+1 = 1 unless this CVS explicitly declares zero.
    fn completion<T>(
        &self,
        unit: &super::VvcAccessUnit<T>,
        opi: Option<&crate::VvcOpi>,
        first: bool,
    ) -> VvcCodecResult<Option<VvcOperatingPoint>> {
        let point = unit.operating_point();
        let ols = opi.and_then(|o| o.opi_ols_idx);
        let htid = opi.and_then(|o| o.opi_htid_plus1);
        // §8.1.1: only a first-AU OPI can select Htid. A later declaration
        // may have a wider bound (§7.4.3.2). Signal the selected substream
        // per §C.6 step 6 before that same OPI can be replayed at a join.
        let narrow = !first && htid.is_some_and(|h| h > point.htid_plus1());
        if ols.is_some_and(|i| i != u32::from(point.ols_index()))
            || (!narrow && htid.is_some_and(|h| h != point.htid_plus1()))
        {
            return Err(VvcCodecError::picture(
                "OPI conflicts with output operating point",
            ));
        }
        let cfg = unit.config();
        let need_ols = ols.is_none()
            && (point.ols_index() != cfg.operating_points().default_index()
                || self
                    .selected
                    .is_some_and(|p| p.ols_index() != point.ols_index()));
        let inherited_zero = point.htid_plus1() == 0 && htid.is_none();
        let need_htid = htid.is_none()
            && (!inherited_zero || opi.is_some() || self.segment_start || self.selected.is_none())
            && (point.highest_tid() != cfg.independent_ols_max_tid(point.ols_index())?
                || self
                    .selected
                    .is_some_and(|p| p.htid_plus1() != point.htid_plus1()));
        if !need_ols && !need_htid && !narrow {
            return Ok(None);
        }
        Ok(Some(if inherited_zero {
            VvcOperatingPoint::try_new(point.ols_index(), 0)?
        } else {
            point
        }))
    }

    /// Return the OPI to insert or replace. A later CRA or GDR does not
    /// itself start a CVS. Both cold and continuous readers must see the
    /// same OPI content, including extension bits.
    pub fn advance<T>(
        &mut self,
        unit: &super::VvcAccessUnit<T>,
    ) -> VvcCodecResult<Option<VvcNalUnit>> {
        let first = matches!(self.policy, OpiPolicy::Start)
            || unit.random_access() == crate::VvcRandomAccess::Idr;
        let explicit = opi_unit(unit.units()).and_then(|(nal, _)| match nal.syntax() {
            VvcSyntax::Opi(opi) => Some((nal, opi)),
            _ => None,
        });
        let refresh = unit.is_decoding_refresh();
        let mut policy = if first {
            OpiPolicy::Unsent
        } else {
            self.policy.clone()
        };
        let replacement = if let OpiPolicy::Sent {
            nal,
            completion,
            declared,
        } = &mut policy
        {
            if let Some((input, opi)) = explicit {
                if declared.replace(*opi).is_some_and(|old| old != *opi) {
                    return Err(VvcCodecError::picture("OPI changes within a CVS"));
                }
                let edited = if let Some(point) = completion {
                    if opi
                        .opi_ols_idx
                        .is_some_and(|i| i != u32::from(point.ols_index()))
                        || opi.opi_htid_plus1.is_some_and(|h| {
                            h != point.htid_plus1()
                                && !(h > point.htid_plus1()
                                    && unit.operating_point().highest_tid() == point.highest_tid())
                                && !(h == 0
                                    && point.htid_plus1() == 1
                                    && unit.operating_point().htid_plus1() == 0)
                        })
                    {
                        return Err(VvcCodecError::picture(
                            "late OPI conflicts with the transmitted OPI",
                        ));
                    }
                    Some(
                        point
                            .encode_opi(input.header(), opi.opi_extension_flag.then_some(input))?,
                    )
                } else {
                    None
                };
                if edited.as_ref().unwrap_or(input).payload() != nal.payload() {
                    return Err(VvcCodecError::picture("OPI changes within a CVS"));
                }
                edited
            } else {
                (self.segment_start && refresh).then(|| nal.as_ref().clone())
            }
        } else {
            let completion = if refresh && (first || self.segment_start || explicit.is_some()) {
                self.completion(unit, explicit.map(|(_, fields)| fields), first)?
            } else {
                None
            };
            let replacement = if let Some(point) = completion {
                let (header, extension) = explicit.map_or(
                    (crate::VvcNaluHeader::new(VvcNaluType::OpiNut), None),
                    |(nal, opi)| (nal.header(), opi.opi_extension_flag.then_some(nal)),
                );
                Some(point.encode_opi(header, extension)?)
            } else {
                None
            };
            if let Some(nal) = replacement.as_ref().or_else(|| explicit.map(|(n, _)| n)) {
                super::config::check_budget(nal.encoded_len())?;
                policy = OpiPolicy::Sent {
                    nal: std::sync::Arc::new(nal.detached()),
                    completion,
                    declared: explicit.map(|(_, opi)| *opi),
                };
            }
            replacement
        };
        self.selected = Some(unit.operating_point());
        self.segment_start = false;
        self.policy = if unit.units().last().is_some_and(|(n, _)| {
            matches!(
                n.header().nal_unit_type,
                VvcNaluType::EosNut | VvcNaluType::EobNut
            )
        }) {
            OpiPolicy::Start
        } else {
            policy
        };
        Ok(replacement)
    }
}

impl VvcVideoParameters {
    pub(super) fn common_picture_timing(&self) -> bool {
        self.general_timing_hrd
            .as_ref()
            .and_then(|hrd| hrd.general_same_pic_timing_in_all_ols_flag)
            == Some(true)
    }

    fn default_ols_index(&self) -> VvcCodecResult<u16> {
        let (index, _) = self
            .output_layer_sets
            .iter()
            .enumerate()
            .max_by_key(|(i, ols)| {
                (
                    ols.sublayers.iter().flatten().count(),
                    ols.vps_ols_output_layer_flag.iter().filter(|&&v| v).count(),
                    Reverse(*i),
                )
            })
            .ok_or_else(|| VvcCodecError::picture("VPS has no output layer set"))?;
        u16::try_from(index).map_err(|_| VvcCodecError::picture("OLS index out of range"))
    }

    /// Resolve an external or signalled choice, using §8.1.1 defaults for
    /// missing fields. Multi-layer OLSs can be inspected even when their
    /// inter-layer references cannot be decoded by a single-layer backend.
    pub fn operating_point(
        &self,
        ols_index: Option<u16>,
        highest_tid: Option<u8>,
    ) -> VvcCodecResult<VvcOperatingPoint> {
        let index = ols_index.map_or_else(|| self.default_ols_index(), Ok)?;
        let limit = self
            .output_layer_sets
            .get(usize::from(index))
            .and_then(|ols| self.profiles.get(usize::from(ols.vps_ols_ptl_idx)))
            .ok_or_else(|| VvcCodecError::picture("unknown VPS output layer set"))?
            .vps_ptl_max_tid;
        VvcOperatingPoint::try_new(index, highest_tid.unwrap_or(limit))?.checked(limit)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LayerChoice {
    Independent(u8),
    Included,
    Excluded,
}

/// Only cache limits and membership for the layer of the bound SPS. The
/// full VPS (including possibly large HRD tables) is not retained twice.
#[derive(Clone, PartialEq, Eq)]
pub(super) enum OperatingPoints {
    Implicit(u8),
    Explicit {
        timing_ols: TimingOls,
        default: u16,
        choices: Box<[LayerChoice]>,
    },
}

impl OperatingPoints {
    pub(super) fn bind(video: &VvcVideoParameters, layer: VvcLayerId) -> VvcCodecResult<Self> {
        let index = (0..=video.additional_layers.len())
            .find(|&i| video.layer_id(i) == Some(layer))
            .ok_or_else(|| VvcCodecError::picture("SPS layer absent from VPS"))?;
        let mut choices = Vec::with_capacity(video.output_layer_sets.len());
        for ols in &video.output_layer_sets {
            let choice = if ols.sublayers[index].is_none() {
                LayerChoice::Excluded
            } else if ols.dpb.is_some() {
                LayerChoice::Included
            } else {
                LayerChoice::Independent(
                    video.profiles[usize::from(ols.vps_ols_ptl_idx)].vps_ptl_max_tid,
                )
            };
            choices.push(choice);
        }
        Ok(Self::Explicit {
            timing_ols: TimingOls::explicit(video),
            default: video.default_ols_index()?,
            choices: choices.into_boxed_slice(),
        })
    }

    pub(super) fn has_single_layer_ols(&self) -> bool {
        match self {
            Self::Implicit(_) => true,
            Self::Explicit { choices, .. } => choices
                .iter()
                .any(|c| matches!(c, LayerChoice::Independent(_))),
        }
    }

    pub(super) fn timing_ols(&self) -> &TimingOls {
        match self {
            Self::Implicit(_) => &TimingOls::INFERRED,
            Self::Explicit { timing_ols, .. } => timing_ols,
        }
    }

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Implicit(_) => 0,
            Self::Explicit {
                choices,
                timing_ols,
                ..
            } => size_of_val(choices.as_ref()) + timing_ols.retained_bytes(),
        }
    }

    fn default_index(&self) -> u16 {
        match self {
            Self::Implicit(_) => 0,
            Self::Explicit { default, .. } => *default,
        }
    }

    fn count(&self) -> usize {
        match self {
            Self::Implicit(_) => 1,
            Self::Explicit { choices, .. } => choices.len(),
        }
    }

    fn choice(&self, index: u16) -> VvcCodecResult<LayerChoice> {
        let choice = match self {
            Self::Implicit(max) => (index == 0).then_some(LayerChoice::Independent(*max)),
            Self::Explicit { choices, .. } => choices.get(usize::from(index)).copied(),
        };
        match choice {
            Some(LayerChoice::Excluded) => {
                Err(VvcCodecError::picture("picture outside selected OLS"))
            }
            Some(choice) => Ok(choice),
            None => Err(VvcCodecError::picture("unknown VPS output layer set")),
        }
    }
}

impl VvcConfig {
    /// H.266 §7.4.6.1. The VPS clock applies to every OLS, including
    /// an independent layer that does not repeat it in its SPS.
    pub fn general_timing_hrd(&self) -> Option<&VvcGeneralTimingHrd> {
        self.hrd_signal().map(|(general, _)| general)
    }

    pub(super) fn hrd_signal(&self) -> Option<(&VvcGeneralTimingHrd, usize)> {
        self.operating_points()
            .timing_ols()
            .hrd_signal()
            .or_else(|| self.sequence().hrd_signal())
    }

    /// Whether any schedule in the active VPS or SPS permits low-delay
    /// operation. Without a selected schedule, rule out late arrival
    /// only when every sublayer excludes it.
    pub fn has_low_delay_hrd(&self) -> bool {
        self.operating_points().timing_ols().has_low_delay_hrd()
            || self.sequence().timing_hrd.as_ref().is_some_and(|hrd| {
                hrd.sublayers
                    .iter()
                    .any(|s| s.low_delay_hrd_flag == Some(true))
            })
    }

    pub(super) fn common_picture_timing(&self) -> bool {
        self.general_timing_hrd()
            .and_then(|hrd| hrd.general_same_pic_timing_in_all_ols_flag)
            == Some(true)
    }

    /// Resolve a single-layer OLS against this SPS and the already bound
    /// VPS. An OLS containing this layer alongside others is insufficient.
    pub fn independent_ols_max_tid(&self, index: u16) -> VvcCodecResult<u8> {
        let LayerChoice::Independent(limit) = self.operating_points().choice(index)? else {
            return Err(VvcCodecError::unsupported("multi-layer target OLS"));
        };
        Ok(limit)
    }
}

/// An exact decoder selection can override the OPI. An external declaration
/// describes the input itself and must agree with its in-band restrictions.
#[derive(Clone, Copy, Default)]
pub(super) enum ExternalSelection {
    #[default]
    Automatic,
    Exact(VvcOperatingPoint),
    Declared {
        ols_index: Option<u16>,
        highest_tid: Option<u8>,
    },
}

impl ExternalSelection {
    pub(super) fn declared(
        ols_index: Option<u16>,
        highest_tid: Option<u8>,
    ) -> VvcCodecResult<Self> {
        if ols_index.is_none() && highest_tid.is_none() {
            return Ok(Self::Automatic);
        }
        VvcOperatingPoint::try_new(
            ols_index.unwrap_or_default(),
            highest_tid.unwrap_or_default(),
        )?;
        Ok(Self::Declared {
            ols_index,
            highest_tid,
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct OperatingState {
    pub(super) external: ExternalSelection,
    pub(super) selected: Option<VvcOperatingPoint>,
    info: OperatingInfo,
}

/// §7.4.3.2 applies to the original physical stream and again to the
/// projected stream. Check it before §C.6 can replace the original OPI.
#[derive(Clone, Default)]
pub(super) struct OperatingInfo {
    declared_ols: Option<u16>,
    declared_htid_plus1: Option<u8>,
    cvs_opi: Option<CvsOpi>,
    inherited_ols_error: Option<&'static str>,
    // A first OPI at a later CRA also describes the earlier pictures of
    // the same CVS (§7.4.3.2). Zero allows only immediate recovery pictures.
    required_htid_plus1: u8,
}

#[derive(Clone)]
struct CvsOpi {
    payload: Bytes,
    ols: Option<u16>,
    htid_plus1: Option<u8>,
}

// §§7.4.2.2, 7.4.2.4.3. The physical AU still contains discarded NALs.
// Keep the OPI and its original tag together for deferred validation.
pub(super) fn opi_unit<T>(units: &[(VvcNalUnit, T)]) -> Option<&(VvcNalUnit, T)> {
    units
        .iter()
        .find(|(n, _)| !n.must_discard() && n.header().nal_unit_type != VvcNaluType::AudNut)
        .filter(|(n, _)| n.header().nal_unit_type == VvcNaluType::OpiNut)
}

impl OperatingInfo {
    pub(super) fn start_cvs(&mut self) {
        self.cvs_opi = None;
        self.inherited_ols_error = None;
        self.required_htid_plus1 = 0;
    }

    pub(super) fn observe<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        required_htid_plus1: u8,
    ) -> VvcCodecResult<()> {
        if let Some((nal, _)) = opi_unit(units)
            && let VvcSyntax::Opi(opi) = nal.syntax()
        {
            if !units.iter().any(|(n, _)| {
                let kind = n.header().nal_unit_type;
                !n.must_discard() && (kind.is_irap() || kind == VvcNaluType::GdrNut)
            }) {
                return Err(VvcCodecError::picture("OPI outside an IRAP or GDR picture"));
            }
            if let Some(previous) = &self.cvs_opi {
                if previous.payload != nal.payload() {
                    return Err(VvcCodecError::picture("OPI changes within a CVS"));
                }
            } else {
                let ols = opi
                    .opi_ols_idx
                    .map(u16::try_from)
                    .transpose()
                    .map_err(|_| VvcCodecError::picture("OLS index out of range"))?;
                if ols.is_some() && ols != self.declared_ols {
                    self.inherited_ols_error = None;
                    self.declared_ols = ols;
                }
                self.declared_htid_plus1 = opi.opi_htid_plus1.or(self.declared_htid_plus1);
                self.cvs_opi = Some(CvsOpi {
                    payload: Bytes::copy_from_slice(nal.payload()),
                    ols,
                    htid_plus1: opi.opi_htid_plus1,
                });
            }
        }
        self.required_htid_plus1 = self.required_htid_plus1.max(required_htid_plus1);
        // The first OPI may arrive at a later CRA or GDR. Until then it
        // can still replace either inherited restriction for this whole
        // CVS. Once present, all further OPIs must be identical.
        if self.cvs_opi.is_some() {
            self.finish_cvs()?;
        }
        Ok(())
    }

    pub(super) fn check_ols(&mut self, result: VvcCodecResult<()>) -> VvcCodecResult<()> {
        match result {
            Err(VvcCodecError::InvalidPicture { reason }) if self.cvs_opi.is_none() => {
                self.inherited_ols_error = Some(reason);
                Ok(())
            }
            other => other,
        }
    }

    pub(super) fn finish_cvs(&self) -> VvcCodecResult<()> {
        if let Some(reason) = self.inherited_ols_error {
            return Err(VvcCodecError::picture(reason));
        }
        if self
            .declared_htid_plus1
            .is_some_and(|htid| self.required_htid_plus1 > htid)
        {
            return Err(VvcCodecError::picture(
                "pictures violate OPI temporal or recovery restriction",
            ));
        }
        Ok(())
    }

    pub(super) fn declared_ols(&self) -> Option<u16> {
        self.declared_ols
    }
}

impl OperatingState {
    pub(super) fn finish_cvs(&self) -> VvcCodecResult<()> {
        self.info.finish_cvs()
    }

    /// Called once for a complete AU. A new CVS replaces only explicitly
    /// signalled fields. The first AU of the bitstream supplies defaults.
    pub(super) fn select<T>(
        &mut self,
        config: &VvcConfig,
        units: &[(VvcNalUnit, T)],
        cvs_start: bool,
        refresh: bool,
        recovery_count: Option<u32>,
        previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<VvcOperatingPoint> {
        let points = config.operating_points();
        let required_htid_plus1 = if refresh && recovery_count.is_none_or(|c| c == 0) {
            0
        } else {
            units
                .iter()
                .filter(|(n, _)| n.header().nal_unit_type.is_vcl())
                .map(|(n, _)| n.header().nuh_temporal_id_plus1.get())
                .max()
                .unwrap_or_default()
        };
        if cvs_start {
            if let Err(error) = self.finish_cvs() {
                previous(error)?;
            }
            self.info.start_cvs();
        }
        self.info.observe(units, required_htid_plus1)?;
        if let Some(declared) = self.info.declared_ols {
            self.info.check_ols(points.choice(declared).map(|_| ()))?;
        }
        let (declared_ols, declared_tid) = match self.external {
            ExternalSelection::Declared {
                ols_index,
                highest_tid,
            } => {
                if ols_index
                    .zip(self.info.declared_ols)
                    .is_some_and(|(a, b)| a != b)
                    || highest_tid
                        .zip(self.info.declared_htid_plus1)
                        .is_some_and(|(tid, opi)| opi > tid + 1)
                {
                    return Err(VvcCodecError::picture(
                        "OPI conflicts with declared operating limits",
                    ));
                }
                (ols_index, highest_tid)
            }
            _ => (None, None),
        };
        let mut selected = match (cvs_start, self.external, self.selected) {
            (false, _, Some(previous)) => previous,
            (_, ExternalSelection::Exact(external), _) => external,
            (_, _, previous) => {
                // §8.1.1 only consults the OPI of the first AU for
                // selection. A late declaration concerns §7.4.3.2 only.
                let first_opi = self.info.cvs_opi.as_ref();
                let ols_index = declared_ols
                    .or_else(|| first_opi.and_then(|opi| opi.ols))
                    .or(previous.map(VvcOperatingPoint::ols_index))
                    .unwrap_or_else(|| points.default_index());
                let limit = config.independent_ols_max_tid(ols_index)?;
                // A stream-wide ceiling can exceed this CVS's signalled
                // range. Preserve OPI zero (IRAP / immediate GDR only).
                let htid_plus1 = first_opi
                    .and_then(|opi| opi.htid_plus1)
                    .or_else(|| declared_tid.map(|tid| tid.min(limit) + 1))
                    .or_else(|| previous.map(VvcOperatingPoint::htid_plus1))
                    .unwrap_or(limit + 1);
                VvcOperatingPoint {
                    ols_index,
                    htid_plus1,
                }
            }
        };
        selected.checked(config.independent_ols_max_tid(selected.ols_index)?)?;
        for (nal, _) in units {
            nal.validate_ols_count(points.count())?;
            let header = nal.header();
            if header.temporal_id() > selected.highest_tid() {
                return Err(VvcCodecError::picture(
                    "temporal ID exceeds operating point",
                ));
            }
        }
        // An inherited IRAP-only indication and ordinary Htid 0 have the
        // same §8.1.1 decode target. A later OPI may lift the former for
        // this CVS. Keep checking the inherited zero at finish_cvs().
        if selected.htid_plus1 == 0
            && !matches!(self.external, ExternalSelection::Exact(_))
            && (self.info.declared_htid_plus1 != Some(0) || self.info.required_htid_plus1 > 0)
        {
            selected.htid_plus1 = 1;
        }
        if self.info.required_htid_plus1 > selected.htid_plus1 {
            return Err(VvcCodecError::picture(
                "pictures violate selected temporal or recovery restriction",
            ));
        }
        self.selected = Some(selected);
        Ok(selected)
    }
}
