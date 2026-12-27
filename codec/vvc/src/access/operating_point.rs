//! H.266 V4 §§7.4.3.2–4 and 8.1.1. An OLS index is neither a VPS
//! layer index nor a nuh_layer_id.
use super::{VvcConfig, VvcSequenceHeader, VvcVideoParameters};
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

impl VvcVideoParameters {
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
        default: u16,
        choices: Box<[LayerChoice]>,
    },
}

impl OperatingPoints {
    pub(super) fn bind(
        video: &VvcVideoParameters,
        layer: VvcLayerId,
        sequence: &VvcSequenceHeader,
    ) -> VvcCodecResult<Self> {
        let s = &sequence.prefix;
        let index = (0..=video.additional_layers.len())
            .find(|&i| video.layer_id(i) == Some(layer))
            .ok_or_else(|| VvcCodecError::picture("SPS layer absent from VPS"))?;
        let mut choices = Vec::with_capacity(video.output_layer_sets.len());
        for (i, ols) in video.output_layer_sets.iter().enumerate() {
            let choice = if ols.sublayers[index].is_none() {
                LayerChoice::Excluded
            } else if let Some(dpb) = &ols.dpb {
                if s.sps_pic_width_max_in_luma_samples > dpb.vps_ols_dpb_pic_width
                    || s.sps_pic_height_max_in_luma_samples > dpb.vps_ols_dpb_pic_height
                    || s.sps_chroma_format_idc as u8 > dpb.vps_ols_dpb_chroma_format as u8
                    || s.sample_format.expect("bound SPS").sps_bitdepth_minus8
                        > dpb.vps_ols_dpb_bitdepth_minus8
                {
                    return Err(VvcCodecError::picture(
                        "SPS exceeds multi-layer OLS DPB limits",
                    ));
                }
                LayerChoice::Included
            } else {
                if video.profile_for_ols(i) != s.profile_tier_level.as_deref() {
                    return Err(VvcCodecError::picture(
                        "VPS and SPS profile-tier-level differ",
                    ));
                }
                LayerChoice::Independent(
                    video.profiles[usize::from(ols.vps_ols_ptl_idx)].vps_ptl_max_tid,
                )
            };
            choices.push(choice);
        }
        Ok(Self::Explicit {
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

    pub(super) fn retained_bytes(&self) -> usize {
        match self {
            Self::Implicit(_) => 0,
            Self::Explicit { choices, .. } => size_of_val(choices.as_ref()),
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

#[derive(Clone, Default)]
pub(super) struct OperatingState {
    pub(super) external: Option<VvcOperatingPoint>,
    selected: Option<VvcOperatingPoint>,
    info: OperatingInfo,
}

/// §7.4.3.2 applies to the original physical stream and again to the
/// projected stream. Check it before §C.6 can replace the original OPI.
#[derive(Clone, Default)]
pub(super) struct OperatingInfo {
    declared_ols: Option<u16>,
    declared_htid_plus1: Option<u8>,
    cvs_opi: Option<Bytes>,
    // A first OPI at a later CRA also describes the earlier pictures of
    // the same CVS (§7.4.3.2). Zero allows only immediate recovery pictures.
    required_htid_plus1: u8,
}

impl OperatingInfo {
    pub(super) fn observe<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        cvs_start: bool,
        required_htid_plus1: u8,
    ) -> VvcCodecResult<()> {
        if cvs_start {
            self.cvs_opi = None;
            self.required_htid_plus1 = 0;
        }
        let aud = units[0].0.header().nal_unit_type == VvcNaluType::AudNut;
        if let Some((nal, _)) = units.get(usize::from(aud))
            && let VvcSyntax::Opi(opi) = nal.syntax()
        {
            if !units.iter().any(|(n, _)| {
                let kind = n.header().nal_unit_type;
                kind.is_irap() || kind == VvcNaluType::GdrNut
            }) {
                return Err(VvcCodecError::picture("OPI outside an IRAP or GDR picture"));
            }
            if let Some(payload) = &self.cvs_opi {
                if payload != nal.payload() {
                    return Err(VvcCodecError::picture("OPI changes within a CVS"));
                }
            } else {
                self.cvs_opi = Some(Bytes::copy_from_slice(nal.payload()));
            }
            if let Some(ols) = opi.opi_ols_idx {
                self.declared_ols = Some(
                    u16::try_from(ols)
                        .map_err(|_| VvcCodecError::picture("OLS index out of range"))?,
                );
            }
            if let Some(htid) = opi.opi_htid_plus1 {
                self.declared_htid_plus1 = Some(htid);
            }
        }
        self.required_htid_plus1 = self.required_htid_plus1.max(required_htid_plus1);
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
    /// Called once for a complete AU. A new CVS replaces only explicitly
    /// signalled fields. The first AU of the bitstream supplies defaults.
    pub(super) fn select<T>(
        &mut self,
        config: &VvcConfig,
        units: &[(VvcNalUnit, T)],
        cvs_start: bool,
        refresh: bool,
        recovery_count: Option<u32>,
    ) -> VvcCodecResult<VvcOperatingPoint> {
        let first = units[0].0.header().nal_unit_type;
        let aud = first == VvcNaluType::AudNut;
        if refresh
            && !aud
            && config.vps().is_some_and(
                |vps| matches!(vps.syntax(), VvcSyntax::Vps(v) if v.vps_max_layers_minus1 > 0),
            )
        {
            return Err(VvcCodecError::picture(
                "multi-layer VPS refresh AU requires an AUD",
            ));
        }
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
        self.info.observe(units, cvs_start, required_htid_plus1)?;
        if let Some(declared) = self.info.declared_ols {
            points.choice(declared)?;
        }
        let selected = match (cvs_start, self.external, self.selected) {
            (false, _, Some(previous)) => previous,
            (_, Some(external), _) => external,
            (_, None, previous) => {
                let ols_index = self
                    .info
                    .declared_ols
                    .or(previous.map(VvcOperatingPoint::ols_index))
                    .unwrap_or_else(|| points.default_index());
                let LayerChoice::Independent(limit) = points.choice(ols_index)? else {
                    return Err(VvcCodecError::unsupported("multi-layer target OLS"));
                };
                let htid_plus1 = self
                    .info
                    .declared_htid_plus1
                    .or(previous.map(VvcOperatingPoint::htid_plus1))
                    .unwrap_or(limit + 1);
                VvcOperatingPoint {
                    ols_index,
                    htid_plus1,
                }
            }
        };
        let LayerChoice::Independent(limit) = points.choice(selected.ols_index)? else {
            return Err(VvcCodecError::unsupported("multi-layer target OLS"));
        };
        selected.checked(limit)?;
        for (nal, _) in units {
            nal.validate_ols_count(points.count())?;
            let header = nal.header();
            if header.temporal_id() > selected.highest_tid() {
                return Err(VvcCodecError::picture(
                    "temporal ID exceeds operating point",
                ));
            }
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
