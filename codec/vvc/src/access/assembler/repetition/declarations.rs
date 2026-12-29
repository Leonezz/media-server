//! H.266 D.8.2–D.10.2 and H.274 §§8.19–8.23 and 8.33.
//! A declaration belongs to the whole source CVS,
//! including SEI messages in NAL units that layer extraction can discard.

use super::{ActivePictures, Source, alpha::AlphaDepths, masks::MaskState, payload, rbsp};
use crate::{
    VvcAccessUnitAssembler, VvcCodecError, VvcCodecResult, VvcNalUnit, VvcNaluType, VvcSyntax,
    access::{layers::bit, splitter::PhysicalPu},
};
use bytes::Bytes;
use codec_h26x::{
    VvcAlphaSignal, VvcAuxiliaryId, VvcLayerRole, VvcManifestDescription,
    VvcScalabilityDimensionInfo, VvcSeiDeclaration,
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};
use wire_codec::WireCodecError;

struct Manifest {
    data: Bytes,
    descriptions: BTreeMap<u16, VvcManifestDescription>,
}

/// Keep one shared layer table across the CVS. A source index is valid
/// only inside the AU that actually carries the declaration.
#[derive(Clone, Debug, Default, Eq)]
pub(in crate::access) struct SdiBinding {
    pub(in crate::access) value: Option<VvcScalabilityDimensionInfo>,
    pub(in crate::access) known_absent: bool,
    source: Option<Source>,
    // The immediate AU only, including pictures with no local ACI.
    alpha_depths: Option<Arc<AlphaDepths>>,
}

impl PartialEq for SdiBinding {
    fn eq(&self, other: &Self) -> bool {
        // Completeness of the reader's CVSS history is provenance, not
        // part of the declaration carried by two otherwise identical AUs.
        self.value == other.value && self.source == other.source
    }
}

impl SdiBinding {
    pub(in crate::access) fn role(&self, layer: crate::VvcLayerId) -> VvcLayerRole {
        self.value
            .as_ref()
            .map_or(VvcLayerRole::Unknown, |info| info.layer_role(layer.get()))
    }

    pub(in crate::access) fn update(&self) -> Option<(usize, u32)> {
        self.source.map(|s| (s.kept, s.offset))
    }

    pub(in crate::access) fn physical_update(&self) -> Option<(usize, u32)> {
        self.source.map(|s| (s.raw, s.offset))
    }

    pub(super) fn alpha_conflicts(&self, layer: crate::VvcLayerId) -> u8 {
        self.alpha_depths.as_ref().map_or(0, |a| a.conflicts(layer))
    }

    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        // A local declaration already owns this table in the SEI NAL.
        let table = self
            .value
            .as_ref()
            .filter(|_| self.source.is_none())
            .map_or(0, VvcScalabilityDimensionInfo::retained_heap_bytes);
        table
            + self
                .alpha_depths
                .as_ref()
                .map_or(0, |_| size_of::<AlphaDepths>() + 2 * size_of::<usize>())
    }
}

#[derive(Clone, Copy, Default)]
enum Crei {
    // A reader seeded with parameter sets can start between CVSS AUs.
    #[default]
    Unknown,
    Absent,
    Present,
}

impl Crei {
    fn check<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        initial: bool,
        targets: u64,
    ) -> Result<(), (usize, VvcCodecError)> {
        if targets == 0 || matches!(self, Self::Present) {
            return Ok(());
        }
        // D.10.2 refers to the first picture in decoding order, which
        // need not be layer zero. A nested message in a later PU can
        // address it. Only actual pictures of this AU establish presence.
        let mut layers = units
            .iter()
            .filter(|(n, _)| !n.must_discard() && n.header().nal_unit_type.is_vcl())
            .map(|(n, _)| bit(n.header().nuh_layer_id));
        let Some(first) = layers.next() else {
            return Ok(());
        };
        let present = layers.fold(first, |all, layer| all | layer);
        if targets & present == 0 {
            return Ok(());
        }
        if matches!(self, Self::Unknown) || (initial && targets & first != 0) {
            *self = Self::Present;
            return Ok(());
        }
        // Locate the first offending NAL only on failure. Each lookup
        // uses the original parser's summary, including omitted messages.
        let index = units
            .iter()
            .position(|(n, _)| {
                !n.must_discard()
                    && matches!(n.syntax(), VvcSyntax::Sei(m)
                    if m.constrained_rasl_layers(n.header().nuh_layer_id.get()) & present != 0)
            })
            .expect("a CREI targeted a present layer");
        Err((
            index,
            VvcCodecError::picture("CREI missing for first picture of CVSS AU"),
        ))
    }
}

// SDI can travel in a different layer than the views it describes. Only
// the physical first AU can prove its absence. A cold or projected reader
// can still compare the declarations it does receive, in either AU order.
#[derive(Clone, Default)]
struct Views {
    first_observed: bool,
    visible_layers: u64,
    dimensions: Option<Bytes>,
    acquisition: Option<Bytes>,
    positions: Option<Bytes>,
    num_views: Option<u8>,
    alpha: Option<bool>,
    // Before an SDI arrives on a cold or projected path, remember the
    // layer IDs that require AUX_DEPTH. Afterwards use the SDI's mask.
    depth_layers: u64,
}

impl Views {
    fn bind_count(&mut self, count: u8) -> VvcCodecResult<()> {
        if *self.num_views.get_or_insert(count) != count {
            return Err(VvcCodecError::picture("multiview count differs from SDI"));
        }
        Ok(())
    }

    fn require_sdi(&self) -> VvcCodecResult<()> {
        if self.first_observed && self.dimensions.is_none() {
            return Err(VvcCodecError::picture(
                "missing scalability dimension information",
            ));
        }
        Ok(())
    }

    fn declare(
        previous: &mut Option<Bytes>,
        retained: &mut usize,
        data: &[u8],
        first_absent: bool,
    ) -> VvcCodecResult<()> {
        if let Some(previous) = previous {
            if previous != data {
                return Err(VvcCodecError::picture(
                    "different multiview declarations in one CVS",
                ));
            }
        } else if first_absent {
            return Err(VvcCodecError::picture(
                "multiview declaration missing in first AU",
            ));
        } else {
            *previous = Some(CvsDeclarations::retain(retained, data)?);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pass {
    First,
    Prefixes,
    Following,
}

#[derive(Clone, Default)]
pub(in crate::access) struct CvsDeclarations {
    pub(in crate::access) sdi: SdiBinding,
    masks: MaskState,
    crei: Crei,
    views: Views,
    manifest: Option<Arc<Manifest>>,
    // Some(empty) remembers that the first AU included a prefix whose
    // description is reserved. Its contents never take part in comparisons.
    prefixes: Option<Arc<HashMap<u16, Bytes>>>,
    retained: usize,
}

impl CvsDeclarations {
    pub(in crate::access) fn take_mask_sources(&mut self) -> Vec<(u8, usize)> {
        self.masks.take_sources()
    }

    pub(in crate::access) fn finish_cvs(&self) -> VvcCodecResult<()> {
        self.masks.finish_cvs()
    }

    pub(in crate::access) fn crei_active(&self) -> bool {
        matches!(self.crei, Crei::Present)
    }

    pub(in crate::access) fn check<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        start: bool,
        layers: u64,
        selected_vps: Option<&VvcNalUnit>,
        mut pictures: ActivePictures<'_>,
    ) -> Result<(), (usize, VvcCodecError)> {
        if start {
            *self = Self::from_au(units, true, layers, selected_vps, &mut pictures)?;
        } else {
            for pu in pictures.physical().iter().filter(|pu| pu.clvss) {
                self.masks.restart(bit(pu.layer));
            }
            self.visit(units, Pass::Following, layers, &mut pictures)?;
        }
        if selected_vps.is_none()
            && self
                .sdi
                .value
                .as_ref()
                .is_some_and(|s| s.auxiliary_layers(VvcAuxiliaryId::ObjectMask) != 0)
        {
            self.masks.observe_depths(pictures.physical());
        }
        Ok(())
    }

    /// Resolve the manifest before even the first prefix in a different NAL.
    /// An isolated non-IDR AU may omit a persistent manifest that requires
    /// ignoring the prefix (D.8.2). Leave such comparisons to the CVS reader.
    pub(in crate::access) fn from_au<T>(
        units: &[(VvcNalUnit, T)],
        first: bool,
        layers: u64,
        selected_vps: Option<&VvcNalUnit>,
        pictures: &mut ActivePictures<'_>,
    ) -> Result<Self, (usize, VvcCodecError)> {
        let mut current = Self::default();
        // §7.4.2.4.2 requires the CVSS AU to carry every layer of the
        // CVS. Even a projected or isolated AU proves this lower bound.
        let visible = layers.count_ones() as u8;
        current.views.visible_layers = layers;
        // The independent reader can also be given a cold non-refresh AU.
        // Its unobserved CVSS cannot prove the absence of a declaration.
        if first
            && units.iter().all(|(n, _)| {
                let kind = n.header().nal_unit_type;
                n.must_discard() || !kind.is_vcl() || kind.is_irap() || kind == VvcNaluType::GdrNut
            })
        {
            current.crei = Crei::Absent;
            current.masks.restart(layers);
            current.views.first_observed = !matches!(
                selected_vps.map(VvcNalUnit::syntax),
                Some(VvcSyntax::Vps(v)) if visible <= v.vps_max_layers_minus1
            );
        }
        current.visit(units, Pass::First, layers, pictures)?;
        current.sdi.known_absent = current.views.first_observed && current.sdi.value.is_none();
        if first || current.manifest.is_some() {
            current.visit(units, Pass::Prefixes, layers, pictures)?;
        }
        Ok(current)
    }

    fn visit<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
        pass: Pass,
        layers: u64,
        pictures: &mut ActivePictures<'_>,
    ) -> Result<(), (usize, VvcCodecError)> {
        let start = pass != Pass::Following;
        let mut targets = 0;
        let mut dependent_views = false;
        let mut alpha = false;
        let mut alpha_depths = None;
        let mut depth = false;
        let mut masks = false;
        let mut discarded = 0;
        if pass != Pass::Prefixes {
            self.sdi.source = None;
        }
        for (index, (nal, _)) in units.iter().enumerate() {
            if nal.must_discard() {
                discarded += 1;
                continue;
            }
            let VvcSyntax::Sei(messages) = nal.syntax() else {
                continue;
            };
            if pass != Pass::Prefixes {
                targets |= messages.constrained_rasl_layers(nal.header().nuh_layer_id.get());
            }
            let mut bytes = None;
            for (header, offset, item) in messages.declarations() {
                // Resolve D.9 prefixes in a separate pass. Visit all other
                // declarations once, in the original NAL and message order.
                if start
                    && (pass == Pass::Prefixes)
                        != matches!(item, VvcSeiDeclaration::PrefixIndication(_))
                {
                    continue;
                }
                if let VvcSeiDeclaration::ScalabilityDimensionInfo(sdi) = &item {
                    if dependent_views
                        || alpha && sdi.auxiliary_layers(VvcAuxiliaryId::Alpha) != 0
                        || depth && sdi.auxiliary_layers(VvcAuxiliaryId::Depth) != 0
                        || masks && sdi.auxiliary_layers(VvcAuxiliaryId::ObjectMask) != 0
                    {
                        return Err((
                            index,
                            VvcCodecError::picture("SDI follows a dependent SEI in the same AU"),
                        ));
                    }
                    self.sdi.source.get_or_insert(Source {
                        raw: index,
                        kept: index - discarded,
                        offset,
                    });
                }
                dependent_views |= matches!(
                    item,
                    VvcSeiDeclaration::MultiviewViewPosition { .. }
                        | VvcSeiDeclaration::MultiviewAcquisitionInfo { .. }
                );
                let (data, aux_layers) =
                    if let Some(mask) = item.auxiliary_layers(nal.header().nuh_layer_id.get()) {
                        // §8.23.2 associates ACI with an actual picture. DRI
                        // (§8.22.2) also targets layers absent in this AU but
                        // known to belong to the CVS from its first AU.
                        let visible =
                            if matches!(item, VvcSeiDeclaration::DepthRepresentationInfo { .. }) {
                                depth = true;
                                layers | self.views.visible_layers
                            } else if matches!(item, VvcSeiDeclaration::ObjectMaskInfo { .. }) {
                                masks = true;
                                layers
                            } else {
                                alpha = true;
                                layers
                            };
                        if visible & mask == 0 {
                            continue;
                        }
                        (Bytes::new(), visible & mask)
                    } else {
                        (
                            payload(bytes.get_or_insert_with(|| rbsp(nal)), header, offset)
                                .map_err(|e| (index, e))?,
                            0,
                        )
                    };
                // Check each declaration, including updates for individual
                // subpictures which need not carry equivalent contents.
                if let VvcSeiDeclaration::AlphaChannel {
                    update: VvcAlphaSignal::Signalled(info),
                    ..
                } = &item
                    && let Some(sdi) = &self.sdi.value
                    && alpha_depths
                        .get_or_insert_with(|| pictures.alpha_depths(sdi))
                        .contradicts(aux_layers, info.alpha_channel_bit_depth_minus8)
                {
                    return Err((
                        index,
                        VvcCodecError::picture("ACI bit depth differs from an associated picture"),
                    ));
                }
                self.observe(
                    (index, item),
                    &data,
                    start,
                    aux_layers,
                    layers,
                    pictures.physical(),
                )
                .map_err(|e| (index, e))?;
            }
        }
        if pass != Pass::Prefixes && self.views.alpha == Some(true) {
            // A different layer's CLVS can restart while an earlier
            // declaration still persists for the target in output order.
            let depths = alpha_depths.or_else(|| {
                self.sdi
                    .value
                    .as_ref()
                    .map(|sdi| pictures.alpha_depths(sdi))
            });
            if self.sdi.alpha_depths.as_deref() != depths.as_ref() {
                self.sdi.alpha_depths = depths.map(Arc::new);
            }
        }
        self.crei.check(units, start, targets)
    }

    fn observe(
        &mut self,
        (index, item): (usize, VvcSeiDeclaration),
        data: &[u8],
        start: bool,
        aux_layers: u64,
        layers: u64,
        pictures: &mut [PhysicalPu],
    ) -> VvcCodecResult<()> {
        match item {
            VvcSeiDeclaration::ScalabilityDimensionInfo(sdi) => {
                let v = &mut self.views;
                if u32::from(sdi.sdi_max_layers_minus1) + 1 < v.visible_layers.count_ones() {
                    return Err(VvcCodecError::picture(
                        "more VCL layers than declared in SDI",
                    ));
                }
                Views::declare(
                    &mut v.dimensions,
                    &mut self.retained,
                    data,
                    !start && v.first_observed,
                )?;
                v.bind_count(sdi.num_views() as u8)?;
                let alpha = sdi.auxiliary_layers(VvcAuxiliaryId::Alpha) != 0;
                if *v.alpha.get_or_insert(alpha) != alpha {
                    return Err(VvcCodecError::picture("SDI lacks a required alpha layer"));
                }
                let depth_layers = sdi.auxiliary_layers(VvcAuxiliaryId::Depth);
                if v.depth_layers & !depth_layers != 0 {
                    return Err(VvcCodecError::picture("SDI lacks a required depth layer"));
                }
                v.depth_layers = depth_layers;
                self.sdi.value = Some(sdi);
            }
            VvcSeiDeclaration::MultiviewViewPosition { num_views }
            | VvcSeiDeclaration::MultiviewAcquisitionInfo { num_views } => {
                let v = &mut self.views;
                v.require_sdi()?;
                let previous = if matches!(item, VvcSeiDeclaration::MultiviewViewPosition { .. }) {
                    &mut v.positions
                } else {
                    &mut v.acquisition
                };
                Views::declare(
                    previous,
                    &mut self.retained,
                    data,
                    !start && v.first_observed,
                )?;
                v.bind_count(num_views)?;
            }
            VvcSeiDeclaration::DepthRepresentationInfo { .. } => {
                self.views.require_sdi()?;
                if self.views.dimensions.is_none() {
                    self.views.depth_layers |= aux_layers;
                } else if aux_layers & !self.views.depth_layers != 0 {
                    return Err(VvcCodecError::picture(
                        "DRI targets a layer not marked AUX_DEPTH in SDI",
                    ));
                }
            }
            VvcSeiDeclaration::ObjectMaskInfo { update, .. } => {
                self.masks.check(
                    self.sdi.value.as_ref(),
                    aux_layers,
                    layers,
                    update.as_ref(),
                    index,
                    pictures,
                )?;
            }
            VvcSeiDeclaration::AlphaChannel { .. } => {
                self.views.require_sdi()?;
                if !*self.views.alpha.get_or_insert(true) {
                    return Err(VvcCodecError::picture("ACI requires an alpha layer in SDI"));
                }
            }
            VvcSeiDeclaration::Manifest(m) => {
                if let Some(previous) = &self.manifest {
                    if previous.data != data {
                        return Err(VvcCodecError::picture("different SEI manifests in one CVS"));
                    }
                } else if start {
                    self.manifest = Some(Arc::new(Manifest {
                        data: Self::retain(&mut self.retained, data)?,
                        descriptions: m.descriptions(),
                    }));
                } else {
                    return Err(VvcCodecError::picture("SEI manifest missing in first AU"));
                }
            }
            VvcSeiDeclaration::PrefixIndication(target) => {
                if start {
                    self.prefixes.get_or_insert_with(Arc::default);
                }
                if let Some(m) = &self.manifest {
                    match m.descriptions.get(&target) {
                        None | Some(VvcManifestDescription::NotExpected) => {
                            return Err(VvcCodecError::picture(
                                "SEI prefix not allowed by manifest",
                            ));
                        }
                        Some(VvcManifestDescription::Reserved(_)) => return Ok(()),
                        _ => {}
                    }
                }
                let Some(prefixes) = &mut self.prefixes else {
                    return Err(VvcCodecError::picture(
                        "SEI prefix indication missing in first AU",
                    ));
                };
                if let Some(previous) = prefixes.get(&target) {
                    if previous != data {
                        return Err(VvcCodecError::picture(
                            "different SEI prefixes for one payload type in a CVS",
                        ));
                    }
                } else {
                    let value = Self::retain(&mut self.retained, data)?;
                    Arc::make_mut(prefixes).insert(target, value);
                }
            }
        }
        Ok(())
    }

    // A new target can first occur arbitrarily late. Give all distinct
    // declarations together at most one AU, and never pin a whole source
    // buffer for a small SEI payload. Keys are bounded by the u(16) target.
    fn retain(retained: &mut usize, data: &[u8]) -> VvcCodecResult<Bytes> {
        let max = VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES;
        let value = retained.saturating_add(data.len());
        if value > max {
            return Err(WireCodecError::LengthOverflow { value, max }.into());
        }
        *retained = value;
        Ok(Bytes::copy_from_slice(data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h26x::VvcSeiDeclaration::PrefixIndication;

    #[test]
    fn only_unique_declarations_consume_cvs_storage() {
        let mut history = CvsDeclarations {
            retained: VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES - 1,
            ..CvsDeclarations::default()
        };
        history
            .observe((0, PrefixIndication(0)), &[9], true, 0, 0, &mut [])
            .unwrap();
        let mut branch = history.clone();
        branch
            .observe((0, PrefixIndication(0)), &[9], false, 0, 0, &mut [])
            .unwrap();
        assert!(
            branch
                .observe((0, PrefixIndication(u16::MAX)), &[9], false, 0, 0, &mut [])
                .is_err()
        );
        assert_eq!(branch.prefixes.as_ref().unwrap().len(), 1);
        assert!(Arc::ptr_eq(
            branch.prefixes.as_ref().unwrap(),
            history.prefixes.as_ref().unwrap()
        ));
        branch
            .check::<()>(&[], true, 0, None, ActivePictures::Unbound)
            .unwrap();
        assert_eq!(branch.retained, 0);
        assert!(branch.prefixes.is_none());
        assert_eq!(
            history.retained,
            VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES
        );
    }
}
