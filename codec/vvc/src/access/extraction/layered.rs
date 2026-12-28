//! Multi-layer output layer sets. Keep the selection, VPS and finite header
//! census together so a later AU cannot silently switch its interpretation.
use super::{
    LAYERS, VvcExtractionSource, VvcIndependentSubBitstream, VvcLayerSurvey, VvcNalRewrite,
    VvcOperatingPoint, VvcPhysicalAccessUnit, VvcVideoParameters, bit, check_au_size,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType,
    access::{VvcDpbParameters, config::same_vps_content, splitter::PhysicalPu},
};
use std::borrow::Cow;
use wire_codec::{ByteReader, WireInspect};

#[derive(Clone, Debug)]
pub enum VvcOlsSelection {
    Independent(VvcIndependentSubBitstream),
    Layered(VvcOlsPlan),
}

impl VvcOlsSelection {
    /// The same numeric OLS can name different layers after a VPS change.
    /// A continuous reader must keep both its projection and VPS mapping.
    pub fn same_target(&self, other: &Self) -> bool {
        if self.rewrite() != other.rewrite() {
            return false;
        }
        match (self, other) {
            (Self::Independent(a), Self::Independent(b)) => {
                same_vps_content(a.vps.as_ref(), b.vps.as_ref())
            }
            (Self::Layered(a), Self::Layered(b)) => same_vps_content(Some(&a.vps), Some(&b.vps)),
            _ => false,
        }
    }

    pub fn operating_point(&self) -> VvcOperatingPoint {
        self.rewrite().target
    }

    pub fn rewrite(&self) -> VvcNalRewrite {
        match self {
            Self::Independent(plan) => plan.rewrite(),
            Self::Layered(plan) => plan.rewrite(),
        }
    }

    /// Apply the same §C.6 tests to previously indexed parameter slots as
    /// to in-band NALs. A removed, newer slot must not mask an earlier one.
    pub fn includes_parameter(&self, h: VvcNaluHeader) -> bool {
        if h.must_discard()
            || !h.nal_unit_type.is_parameter_set()
            || h.temporal_id() > self.operating_point().highest_tid()
        {
            return false;
        }
        if h.nal_unit_type == VvcNaluType::VpsNut {
            return true;
        }
        match self {
            Self::Independent(plan) => h.nuh_layer_id == plan.layer_id(),
            Self::Layered(plan) => plan.allows_layer(h),
        }
    }

    pub fn extract_au<T>(
        &self,
        au: VvcPhysicalAccessUnit<T>,
    ) -> VvcCodecResult<Vec<(VvcNalUnit, VvcExtractionSource<T>)>> {
        match self {
            Self::Independent(plan) => plan.extract_au(au.into_units()),
            Self::Layered(plan) => plan.extract_au(au),
        }
    }
}

/// A selected multi-layer OLS. The masks use nuh_layer_id, not the VPS
/// layer index. In particular, a zero temporal count does not exclude a
/// reference layer's IRAP pictures or GDR with immediate recovery.
#[derive(Debug, Clone)]
pub struct VvcOlsPlan {
    pub(in crate::access) vps: VvcNalUnit,
    rewrite: VvcNalRewrite,
    output: u64,
    sublayers: [u8; LAYERS],
    observed: [u8; LAYERS],
    ols_count: usize,
    dpb: VvcDpbParameters,
}

impl VvcOlsPlan {
    /// Rebind an already selected multi-layer OLS to the exact VPS used
    /// at its CVSS, using the recording's original VCL header survey. This
    /// is a replay of §8.1.1, not a new external sublayer request (§C.6).
    pub fn restore(
        vps: &VvcNalUnit,
        target: VvcOperatingPoint,
        survey: VvcLayerSurvey,
    ) -> VvcCodecResult<Self> {
        if !matches!(vps.syntax(), crate::VvcSyntax::Vps(_)) {
            return Err(VvcCodecError::picture("missing selected OLS VPS"));
        }
        super::check_budget(vps.encoded_len())?;
        let video =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(vps.payload().clone()))?;
        let index = target.ols_index();
        video.operating_point(Some(index), Some(target.highest_tid()))?;
        if !video.output_layer_sets[usize::from(index)].is_multilayer() {
            return Err(VvcCodecError::picture("expected a multi-layer OLS"));
        }
        Self::explicit(vps, target, &video, survey, false)
    }

    pub(super) fn explicit(
        vps: &VvcNalUnit,
        target: VvcOperatingPoint,
        video: &VvcVideoParameters,
        survey: VvcLayerSurvey,
        requested: bool,
    ) -> VvcCodecResult<Self> {
        let ols = &video.output_layer_sets[usize::from(target.ols_index())];
        let mut sublayers = [0; LAYERS];
        let mut layers = 0;
        let mut output = 0;
        let mut supported_tids = 0;
        for (i, count) in ols.sublayers.iter().enumerate() {
            let id = video.layer_id(i).expect("VPS layer index");
            if let Some(count) = *count {
                let idx = usize::from(id.get());
                let tids = survey.observed[idx];
                if tids & 1 == 0 {
                    return Err(VvcCodecError::picture("target OLS lacks a base sublayer"));
                }
                supported_tids |= tids & ((1u8 << count.max(1)) - 1);
                layers |= bit(id);
                sublayers[idx] = count;
                if ols.vps_ols_output_layer_flag[i] {
                    output |= bit(id);
                }
            }
        }
        let mut observed_layers = 0;
        for (i, &tids) in survey.observed.iter().enumerate() {
            if tids != 0 {
                observed_layers |= 1u64 << i;
            }
        }
        if requested && supported_tids & (1 << target.highest_tid()) == 0 {
            return Err(VvcCodecError::picture("target temporal sublayer absent"));
        }
        let table = ols.dpb.expect("multi-layer OLS").vps_ols_dpb_params_idx;
        let limits = &video.dpb_parameters[usize::from(table)].sublayers;
        let index = if limits.len() == 1 {
            0
        } else {
            usize::from(target.highest_tid())
        };
        let same_timing = video
            .general_timing_hrd
            .as_ref()
            .and_then(|hrd| hrd.general_same_pic_timing_in_all_ols_flag)
            .unwrap_or(false);
        Ok(Self {
            vps: vps.detached(),
            rewrite: VvcNalRewrite {
                target,
                layers,
                removes_layers: observed_layers & !layers != 0,
                same_timing,
            },
            output,
            sublayers,
            observed: survey.observed,
            ols_count: video.output_layer_sets.len(),
            dpb: limits[index].clone(),
        })
    }

    pub fn operating_point(&self) -> VvcOperatingPoint {
        self.rewrite.target
    }

    pub fn rewrite(&self) -> VvcNalRewrite {
        self.rewrite
    }

    pub fn dpb_parameters(&self) -> &VvcDpbParameters {
        &self.dpb
    }

    pub fn is_output_layer(&self, id: VvcLayerId) -> bool {
        self.output & bit(id) != 0
    }

    pub fn sublayer_count(&self, id: VvcLayerId) -> Option<u8> {
        (self.rewrite.layers & bit(id) != 0).then(|| self.sublayers[usize::from(id.get())])
    }

    fn allows_layer(&self, h: VvcNaluHeader) -> bool {
        self.sublayer_count(h.nuh_layer_id).is_some_and(|n| {
            !matches!(
                h.nal_unit_type,
                VvcNaluType::PrefixApsNut | VvcNaluType::SuffixApsNut
            ) || h.temporal_id() < n
        })
    }

    pub(in crate::access) fn check_nal(&self, nal: &VvcNalUnit) -> VvcCodecResult<()> {
        nal.validate_ols_count(self.ols_count)?;
        let h = nal.header();
        if h.temporal_id() > self.operating_point().highest_tid()
            || (!self.allows_layer(h) && !nal.unconstrained_layer())
        {
            return Err(VvcCodecError::picture("NAL outside projected OLS"));
        }
        Ok(())
    }

    pub(in crate::access) fn keep_picture(&self, pu: PhysicalPu) -> bool {
        pu.temporal_id <= self.operating_point().highest_tid()
            && self
                .sublayer_count(pu.layer)
                .is_some_and(|count| pu.immediate || pu.temporal_id < count)
    }

    /// §C.6 steps 2–9. Parameter sets surviving the removal of the last
    /// VCL remain in order and are consumed by the next projected picture.
    pub fn extract_au<T>(
        &self,
        au: VvcPhysicalAccessUnit<T>,
    ) -> VvcCodecResult<Vec<(VvcNalUnit, VvcExtractionSource<T>)>> {
        use VvcNaluType::*;
        if !same_vps_content(au.video.vps.as_ref(), Some(&self.vps)) {
            return Err(VvcCodecError::picture(
                "active VPS changed during extraction",
            ));
        }
        let mut kept = 0;
        let mut irap = true;
        let mut gdr = true;
        for &pu in &au.pictures {
            if self.observed[usize::from(pu.layer.get())] & (1 << pu.temporal_id) == 0 {
                return Err(VvcCodecError::picture(
                    "VCL header not covered by input index",
                ));
            }
            if self.keep_picture(pu) {
                kept |= bit(pu.layer);
                irap &= !pu.mixed && pu.kind.is_irap();
                gdr &= !pu.mixed && pu.kind == GdrNut;
            }
        }
        let refresh = kept != 0 && kept == au.cvs_layers & self.rewrite.layers && (irap || gdr);
        let mut i = 0;
        let mut bytes = 0;
        let mut output = Vec::new();
        for (n, (nal, source)) in au.units.into_iter().enumerate() {
            if au.pictures.get(i + 1).is_some_and(|p| p.start == n) {
                i += 1;
            }
            if nal.must_discard() {
                continue;
            }
            nal.validate_ols_count(self.ols_count)?;
            let h = nal.header();
            let kind = h.nal_unit_type;
            if h.temporal_id() > self.operating_point().highest_tid()
                || (!self.allows_layer(h) && !nal.unconstrained_layer())
            {
                continue;
            }
            let removed_pu = kept & bit(au.pictures[i].layer) == 0;
            let remove = match kind {
                PhNut | FdNut => removed_pu,
                PrefixSeiNut | SuffixSeiNut => removed_pu && !nal.unconstrained_layer(),
                AudNut | OpiNut => kept == 0,
                _ => kind.is_vcl() && removed_pu,
            };
            if remove {
                continue;
            }
            let item = match self.rewrite.transform(&nal, refresh)? {
                None => continue,
                Some(Cow::Owned(rewritten)) => (rewritten, VvcExtractionSource::Rewritten(source)),
                Some(Cow::Borrowed(_)) => (nal, VvcExtractionSource::Original(source)),
            };
            bytes += item.0.encoded_len();
            check_au_size(output.len() + 1, bytes)?;
            output.push(item);
        }
        Ok(output)
    }
}
