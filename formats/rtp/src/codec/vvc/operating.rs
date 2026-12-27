//! RFC 9328 §§7.2, 7.3.4. Keep the declared limits and trusted parameter
//! sets together across both directions, including a restart after loss.
use std::{fmt, sync::Arc};

use codec_vvc::{
    VvcAccessUnitAssembler, VvcConfig, VvcLayerId, VvcNalUnit, VvcNaluType, VvcProfileTierLevel,
    access::VvcVideoParameters,
};
use wire_codec::{ByteReader, WireInspect};

use super::{
    VvcInterleaving, VvcSendMode,
    parameters::{DEFAULT_LEVEL, DEFAULT_PROFILE},
};
use crate::errors::{RtpError, RtpResult};

pub(super) fn profile(config: &VvcConfig) -> RtpResult<&VvcProfileTierLevel> {
    config
        .sequence()
        .prefix
        .profile_tier_level
        .as_deref()
        .ok_or(RtpError::VvcConfiguration(
            "missing single-layer profile-tier-level",
        ))
}

/// H.266 §7.4.4.1 infers an absent sublayer level from the next higher
/// sublayer, ultimately general_level_idc. An SDP ceiling may exceed the
/// actual highest represented sublayer.
pub(super) fn level(ptl: &VvcProfileTierLevel, tid: Option<u8>) -> u8 {
    tid.and_then(|id| {
        ptl.sublayer_level_idc
            .iter()
            .skip(usize::from(id))
            .flatten()
            .next()
            .copied()
    })
    .unwrap_or(ptl.general_level_idc)
}

/// Keep only the selected VPS evidence, not all of its HRD and DPB tables.
pub(super) struct DeclaredOls {
    id: u16,
    vps: VvcNalUnit,
    layer: VvcLayerId,
    pub(super) ptl: VvcProfileTierLevel,
}

impl DeclaredOls {
    fn trusted_vps(vps: Option<&VvcNalUnit>) -> RtpResult<&VvcNalUnit> {
        vps.filter(|n| n.header().nal_unit_type == VvcNaluType::VpsNut)
            .ok_or(RtpError::VvcConfiguration(
                "sprop-ols-id requires a known VPS",
            ))
    }

    pub(super) fn validate(id: u16, config: &VvcConfig) -> RtpResult<&VvcNalUnit> {
        let vps = Self::trusted_vps(config.vps())?;
        // VvcConfig already resolved the VPS graph and matched the PTL
        // of each independent OLS containing this SPS. Don't parse it twice.
        config.independent_ols_max_tid(id)?;
        Ok(vps)
    }

    pub(super) fn from_config(id: u16, config: &VvcConfig) -> RtpResult<Self> {
        let vps = Self::validate(id, config)?;
        Ok(Self {
            id,
            vps: vps.clone(),
            layer: config.layer_id(),
            ptl: profile(config)?.clone(),
        })
    }

    pub(super) fn from_vps(id: u16, vps: Option<&VvcNalUnit>) -> RtpResult<Self> {
        let vps = Self::trusted_vps(vps)?;
        let video =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(vps.payload().clone()))?;
        let index = usize::from(id);
        let ols = video
            .output_layer_sets
            .get(index)
            .ok_or(RtpError::VvcConfiguration("unknown VPS output layer set"))?;
        if ols.is_multilayer() {
            return Err(RtpError::VvcConfiguration("multi-layer target OLS"));
        }
        let layer = ols
            .sublayers
            .iter()
            .position(Option::is_some)
            .and_then(|i| video.layer_id(i))
            .ok_or(RtpError::VvcConfiguration("missing OLS output layer"))?;
        let ptl = video
            .profile_for_ols(index)
            .ok_or(RtpError::VvcConfiguration("missing OLS profile-tier-level"))?;
        Ok(Self {
            id,
            vps: vps.clone(),
            layer,
            ptl: ptl.clone(),
        })
    }

    pub(super) fn check_config(&self, config: &VvcConfig) -> RtpResult<()> {
        if config.layer_id() != self.layer
            || !config.is_independent_layer()
            || config.vps().map(VvcNalUnit::payload) != Some(self.vps.payload())
        {
            return Err(RtpError::VvcConfiguration(
                "configuration outside sprop-ols-id",
            ));
        }
        Ok(())
    }
}

/// A validated bitstream declaration. An explicit OLS can be bound from
/// its VPS before the first in-band SPS and PPS activate a configuration.
#[derive(Clone, Default)]
pub struct RtpVvcBinding {
    pub(super) config: Option<VvcConfig>,
    pub(super) interleaving: Option<VvcInterleaving>,
    pub(super) ols: Option<Arc<DeclaredOls>>,
    pub(super) sublayer_id: Option<u8>,
}

impl fmt::Debug for RtpVvcBinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtpVvcBinding")
            .field("config", &self.config)
            .field("interleaving", &self.interleaving)
            .field("ols_id", &self.ols_id())
            .field("sublayer_id", &self.sublayer_id)
            .finish()
    }
}

impl RtpVvcBinding {
    pub fn config(&self) -> Option<&VvcConfig> {
        self.config.as_ref()
    }

    pub fn interleaving(&self) -> Option<VvcInterleaving> {
        self.interleaving
    }

    pub fn ols_id(&self) -> Option<u16> {
        self.ols.as_ref().map(|ols| ols.id)
    }

    pub fn sublayer_id(&self) -> Option<u8> {
        self.sublayer_id
    }

    pub fn send_mode(&self) -> RtpResult<VvcSendMode> {
        VvcSendMode::from_interleaving(self.interleaving)?
            .with_selection(self.ols_id(), self.sublayer_id)
    }

    pub(super) fn has_selection(&self) -> bool {
        self.ols.is_some() || self.sublayer_id.is_some()
    }

    pub(super) fn assembler(
        &self,
        baseline: Option<&VvcConfig>,
    ) -> RtpResult<VvcAccessUnitAssembler> {
        let assembler = if let Some(config) = baseline {
            VvcAccessUnitAssembler::with_config(config.clone())
        } else if let Some(ols) = &self.ols {
            VvcAccessUnitAssembler::try_with_parameter_sets([&ols.vps])?
        } else {
            VvcAccessUnitAssembler::default()
        };
        Ok(assembler.with_operating_limits(self.ols_id(), self.sublayer_id)?)
    }

    pub(super) fn check_units(&self, units: &[VvcNalUnit]) -> RtpResult<()> {
        if !self.has_selection() {
            return Ok(());
        }
        for unit in units {
            let h = unit.header();
            if self.sublayer_id.is_some_and(|tid| h.temporal_id() > tid) {
                return Err(RtpError::VvcConfiguration("NAL exceeds sprop-sublayer-id"));
            }
            // Even an inactive replacement must not redefine the meaning
            // of the signalled OLS. The VPS header's layer is unconstrained.
            if let Some(ols) = &self.ols
                && h.nal_unit_type == VvcNaluType::VpsNut
                && unit.payload() != ols.vps.payload()
            {
                return Err(RtpError::VvcConfiguration("VPS differs from sprop-vps"));
            }
        }
        Ok(())
    }

    /// In-band changes can lower the level but cannot widen the declaration.
    pub(super) fn check_config(&self, actual: &VvcConfig) -> RtpResult<()> {
        let ptl = profile(actual)?;
        let expected = if let Some(ols) = &self.ols {
            ols.check_config(actual)?;
            Some(&ols.ptl)
        } else {
            self.config.as_ref().map(profile).transpose()?
        };
        let actual_level = level(ptl, self.sublayer_id);
        let allowed = if let Some(expected) = expected {
            ptl.general_profile_idc == expected.general_profile_idc
                && ptl.general_tier_flag == expected.general_tier_flag
                && actual_level <= level(expected, self.sublayer_id)
                && ptl.general_sub_profile_idc == expected.general_sub_profile_idc
                && ptl.ptl_frame_only_constraint_flag == expected.ptl_frame_only_constraint_flag
                && ptl.ptl_multilayer_enabled_flag == expected.ptl_multilayer_enabled_flag
                && ptl.constraints == expected.constraints
        } else {
            ptl.general_profile_idc == DEFAULT_PROFILE
                && !ptl.general_tier_flag
                && actual_level <= DEFAULT_LEVEL
                && ptl.general_sub_profile_idc.is_empty()
                && ptl.ptl_frame_only_constraint_flag
                && ptl.constraints.is_none()
        };
        if !allowed || (ptl.ptl_multilayer_enabled_flag && self.ols.is_none()) {
            return Err(RtpError::VvcConfiguration(
                "in-band SPS exceeds the negotiated profile-tier-level",
            ));
        }
        Ok(())
    }
}
