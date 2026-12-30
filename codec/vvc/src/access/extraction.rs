//! H.266 V4 §C.6 sub-bitstream extraction.
//! The input is externally delimited. The stream-wide layer census needs
//! only NAL headers and can be obtained from an existing sample index.
use super::{
    VvcAccessUnitAssembler, VvcConfig, VvcOperatingPoint, VvcPhysicalAccessUnit,
    VvcVideoParameters,
    assembler::{
        ActivePictures, AuSei, CvsDeclarations, PuSei, TimingOls, aud_nal, check_au_size,
        check_non_vcl_header,
    },
    config::check_budget,
    constraints::{ExternalLimits, dci::DciProfiles},
    layers::bit,
};
mod layered;
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax,
};
use bytes::Bytes;
use codec_h26x::{VvcSeiOrigins, VvcSeiProjection};
pub use layered::{VvcOlsPlan, VvcOlsSelection};
use wire_codec::{
    BitRead, BitWrite, ByteReader, MsbBitWriter, RbspBitCursor, RbspByteCursor, WireInspect,
    inspect::OwnedRbspBitReader,
};

/// A rewritten NAL is derived from a physical source, but its new payload
/// cannot be mapped to that source's byte range. The original tag survives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcExtractionSource<T> {
    Original(T),
    Rewritten(T),
    /// C.6 step 9 promoted nested SEI records to the NAL level.
    Promoted(T, VvcSeiOrigins),
}

impl<T> VvcExtractionSource<T> {
    pub fn original(&self) -> &T {
        match self {
            Self::Original(source) | Self::Rewritten(source) | Self::Promoted(source, _) => source,
        }
    }
}

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;

/// A bounded summary of the VCL headers in the original input. This is
/// independent of how the input records were buffered or indexed.
#[derive(Clone, Copy, Debug)]
pub struct VvcLayerSurvey {
    observed: [u8; LAYERS],
}

impl Default for VvcLayerSurvey {
    fn default() -> Self {
        Self {
            observed: [0; LAYERS],
        }
    }
}

impl FromIterator<VvcNaluHeader> for VvcLayerSurvey {
    fn from_iter<I: IntoIterator<Item = VvcNaluHeader>>(iter: I) -> Self {
        let mut survey = Self::default();
        for header in iter {
            survey.observe(header);
        }
        survey
    }
}

impl VvcLayerSurvey {
    pub fn observe(&mut self, header: VvcNaluHeader) {
        if !header.must_discard() && header.nal_unit_type.is_vcl() {
            self.observed[usize::from(header.nuh_layer_id.get())] |= 1 << header.temporal_id();
        }
    }

    pub fn is_multilayer(&self) -> bool {
        self.observed
            .iter()
            .filter(|&&tids| tids != 0)
            .nth(1)
            .is_some()
    }

    fn restricted_to(&self, layers: impl IntoIterator<Item = VvcLayerId>) -> Self {
        let mut scoped = Self::default();
        for layer in layers {
            let i = usize::from(layer.get());
            scoped.observed[i] = self.observed[i];
        }
        scoped
    }

    /// Resolve §8.1.1 against the VPS actually referenced at a CVS start.
    /// A missing OPI field at a later CVS inherits only that field from
    /// the previous selection. Callers may override both from outside.
    pub fn select<T>(
        &self,
        first_au: &VvcPhysicalAccessUnit<T>,
        external: Option<VvcOperatingPoint>,
        previous: Option<VvcOperatingPoint>,
    ) -> VvcCodecResult<VvcIndependentSubBitstream> {
        match self.select_ols(first_au, external, previous)? {
            VvcOlsSelection::Independent(plan) => Ok(plan),
            VvcOlsSelection::Layered(_) => {
                Err(VvcCodecError::unsupported("multi-layer target OLS"))
            }
        }
    }

    /// Resolve the OLS with the same precedence as §8.1.1, including
    /// independent groups and OLSs with inter-layer dependencies.
    pub fn select_ols<T>(
        &self,
        first_au: &VvcPhysicalAccessUnit<T>,
        external: Option<VvcOperatingPoint>,
        previous: Option<VvcOperatingPoint>,
    ) -> VvcCodecResult<VvcOlsSelection> {
        if !first_au.starts_cvs() {
            return Err(VvcCodecError::picture("OLS selection outside a CVS start"));
        }
        let opi = first_au
            .units()
            .iter()
            .find_map(|(nal, _)| match nal.syntax() {
                VvcSyntax::Opi(info) => Some(info),
                _ => None,
            });
        let index = external
            .map(VvcOperatingPoint::ols_index)
            .or_else(|| opi.and_then(|o| o.opi_ols_idx).map(|i| i as u16))
            .or_else(|| previous.map(VvcOperatingPoint::ols_index));
        let tid = external
            .map(VvcOperatingPoint::highest_tid)
            .or_else(|| {
                opi.and_then(|o| o.opi_htid_plus1)
                    .map(|n| n.saturating_sub(1))
            })
            .or_else(|| previous.map(VvcOperatingPoint::highest_tid));
        let source = &first_au.video;
        // §§7.4.3.3–4 constrain the current CVS, whose layer membership
        // is verified by the physical splitter. An earlier or later CVS
        // may use another VPS (including the inferred single-layer VPS).
        let mut plan = if let Some(vps) = &source.vps {
            let video = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                vps.payload().clone(),
            ))?;
            let target = video.operating_point(index, tid)?;
            if video.output_layer_sets[usize::from(target.ols_index())].is_multilayer() {
                return VvcOlsPlan::explicit(
                    vps,
                    target,
                    &video,
                    *self,
                    external.is_some(),
                    source.same_timing,
                )
                .map(VvcOlsSelection::Layered);
            }
            let scoped = self.restricted_to(
                (0..=video.additional_layers.len())
                    .map(|i| video.layer_id(i).expect("VPS layer index")),
            );
            VvcIndependentSubBitstream::explicit(vps, target, &video, scoped)?
        } else {
            let target =
                VvcOperatingPoint::try_new(index.unwrap_or(0), tid.unwrap_or(source.max_tid))?;
            let scoped = self.restricted_to([source.layer]);
            VvcIndependentSubBitstream::inferred(source.layer, source.max_tid, target, scoped)?
        };
        // §C.6 step 9, in contrast, explicitly uses the entire bitstream.
        plan.removes_layers = self.is_multilayer();
        plan.same_timing |= source.same_timing;
        plan.cvs_layers = Some(first_au.cvs_layers);
        // Under §8.1.1 the default Htid is an upper bound. A short
        // recording may finish before the highest sublayer appears.
        Ok(VvcOlsSelection::Independent(if external.is_some() {
            plan.require_target_sublayer()?
        } else {
            plan
        }))
    }
}

/// Replay a previously committed §C.6 NAL rewrite from its original bytes.
/// The decision contains no media bytes or reference to an input buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcNalRewrite {
    target: VvcOperatingPoint,
    layers: u64,
    same_timing: bool,
    removes_layers: bool,
}

/// Extraction plan for one active VPS. Retain the selected VPS, compact
/// OLS timing targets and the observed VCL temporal identifiers.
/// Rebuild the plan if the referenced VPS changes.
#[derive(Clone, Debug)]
pub struct VvcIndependentSubBitstream {
    vps: Option<VvcNalUnit>,
    target: VvcOperatingPoint,
    layer: VvcLayerId,
    observed: [u8; LAYERS],
    timing_ols: TimingOls,
    header_limits: ExternalLimits,
    cvs_layers: Option<u64>,
    same_timing: bool,
    removes_layers: bool,
}

impl VvcIndependentSubBitstream {
    /// Supply the active VPS and the headers of the complete input bitstream.
    /// §C.6 step 9 depends on VCL layers in the input, including higher
    /// temporal sublayers, not on the VPS layer count or the current AU.
    pub fn try_new(
        vps: &VvcNalUnit,
        target: VvcOperatingPoint,
        headers: impl IntoIterator<Item = VvcNaluHeader>,
    ) -> VvcCodecResult<Self> {
        if !matches!(vps.syntax(), VvcSyntax::Vps(_)) {
            return Err(VvcCodecError::picture("expected a VPS for OLS extraction"));
        }
        check_budget(vps.encoded_len())?;
        let video =
            VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(vps.payload().clone()))?;
        let target = video.operating_point(Some(target.ols_index()), Some(target.highest_tid()))?;
        Self::explicit(vps, target, &video, headers.into_iter().collect())?
            .require_target_sublayer()
    }

    fn explicit(
        vps: &VvcNalUnit,
        target: VvcOperatingPoint,
        video: &VvcVideoParameters,
        survey: VvcLayerSurvey,
    ) -> VvcCodecResult<Self> {
        let ols = &video.output_layer_sets[usize::from(target.ols_index())];
        if ols.is_multilayer() {
            return Err(VvcCodecError::unsupported("multi-layer target OLS"));
        }
        // §C.6 step 4 cannot remove another NAL here. For a singleton OLS
        // the output layer has exactly vps_ptl_max_tid + 1 sublayers, even
        // when the VPS also describes other dependent output layers.
        let index = ols
            .vps_ols_output_layer_flag
            .iter()
            .position(|&flag| flag)
            .ok_or_else(|| VvcCodecError::picture("no output layer in target OLS"))?;
        let layer = video
            .layer_id(index)
            .ok_or_else(|| VvcCodecError::picture("unknown output layer"))?;
        let mut present = [false; LAYERS];
        for i in 0..=video.additional_layers.len() {
            let id = video.layer_id(i).expect("VPS layer index");
            present[usize::from(id.get())] = true;
        }
        Self::survey(Some((vps, video)), target, layer, &present, survey)
    }

    /// Also handles the inferred, single-layer VPS for an SPS referring to
    /// VPS ID zero. The target layer must match the supplied configuration.
    pub fn for_config(
        config: &VvcConfig,
        target: VvcOperatingPoint,
        headers: impl IntoIterator<Item = VvcNaluHeader>,
    ) -> VvcCodecResult<Self> {
        let layer = config.layer_id();
        let mut plan = if let Some(vps) = config.vps() {
            let plan = Self::try_new(vps, target, headers)?;
            if plan.layer != layer {
                return Err(VvcCodecError::picture(
                    "target OLS does not match configuration",
                ));
            }
            plan
        } else {
            Self::inferred(
                layer,
                config.sequence().prefix.sps_max_sublayers_minus1,
                target,
                headers.into_iter().collect(),
            )?
            .require_target_sublayer()?
        };
        plan.same_timing |= config.common_picture_timing();
        Ok(plan)
    }

    fn inferred(
        layer: VvcLayerId,
        max_tid: u8,
        target: VvcOperatingPoint,
        survey: VvcLayerSurvey,
    ) -> VvcCodecResult<Self> {
        if target.ols_index() != 0 || target.highest_tid() > max_tid {
            return Err(VvcCodecError::picture(
                "operating point outside inferred VPS",
            ));
        }
        let mut present = [false; LAYERS];
        present[usize::from(layer.get())] = true;
        let target = VvcOperatingPoint::try_new(0, target.highest_tid())?;
        Self::survey(None, target, layer, &present, survey)
    }

    fn survey(
        active: Option<(&VvcNalUnit, &VvcVideoParameters)>,
        target: VvcOperatingPoint,
        layer: VvcLayerId,
        present: &[bool; LAYERS],
        survey: VvcLayerSurvey,
    ) -> VvcCodecResult<Self> {
        let observed = survey.observed;
        for (&tids, &known) in observed.iter().zip(present) {
            if tids != 0 && !known {
                return Err(VvcCodecError::picture("VCL layer absent from active VPS"));
            }
        }
        let tids = observed[usize::from(layer.get())];
        if tids & 1 == 0 {
            return Err(VvcCodecError::picture("target OLS lacks a base sublayer"));
        }
        let video = active.map(|(_, v)| v);
        Ok(Self {
            vps: active.map(|(nal, _)| nal.detached()),
            target,
            layer,
            observed,
            timing_ols: video.map_or(TimingOls::INFERRED, TimingOls::explicit),
            header_limits: video.map(ExternalLimits::new).unwrap_or_default(),
            cvs_layers: None,
            same_timing: video.is_some_and(VvcVideoParameters::common_picture_timing),
            removes_layers: survey.is_multilayer(),
        })
    }

    /// For an explicitly requested extraction, require the actual VCL
    /// evidence specified in the conformance conditions of §C.6.
    fn require_target_sublayer(self) -> VvcCodecResult<Self> {
        let tids = self.observed[usize::from(self.layer.get())];
        if tids & (1 << self.target.highest_tid()) == 0 {
            return Err(VvcCodecError::picture("target temporal sublayer absent"));
        }
        Ok(self)
    }

    pub fn operating_point(&self) -> VvcOperatingPoint {
        self.target
    }

    pub fn layer_id(&self) -> VvcLayerId {
        self.layer
    }

    /// Keep this for rewritten NAL units, including promoted SEI messages.
    pub fn rewrite(&self) -> VvcNalRewrite {
        VvcNalRewrite {
            target: self.target,
            layers: bit(self.layer),
            same_timing: self.same_timing,
            removes_layers: self.removes_layers,
        }
    }

    /// Create a reader for the projected stream with the target selection
    /// even when no OPI was present. An out-of-band VPS is not inserted as
    /// a fabricated in-band NAL. Supply any additional out-of-band slots
    /// with VvcAccessUnitAssembler::supply_missing_parameters.
    pub fn assembler<T>(&self) -> VvcCodecResult<VvcAccessUnitAssembler<VvcExtractionSource<T>>> {
        Ok(
            VvcAccessUnitAssembler::try_with_parameter_sets(self.vps.iter())?
                .with_operating_point(self.target),
        )
    }

    /// Extract from one externally delimited input AU. Pass every returned
    /// NAL, in order, to the same assembler. Do not flush at removed pictures:
    /// §C.6 step 5 preserves surviving parameter sets for later pictures.
    /// Use the physical splitter to check persistent declarations across
    /// source AUs, including those removed from the selected OLS.
    pub fn extract_au<T>(
        &self,
        units: Vec<(VvcNalUnit, T)>,
    ) -> VvcCodecResult<Vec<(VvcNalUnit, VvcExtractionSource<T>)>> {
        self.extract(units, Some(DciProfiles::default()))
    }

    fn extract<T>(
        &self,
        units: Vec<(VvcNalUnit, T)>,
        profiles: Option<DciProfiles>,
    ) -> VvcCodecResult<Vec<(VvcNalUnit, VvcExtractionSource<T>)>> {
        let picture = self.picture(&units, profiles)?;
        let mut output = Vec::new();
        let mut bytes = 0;
        for (nal, source) in units {
            let header = nal.header();
            let kind = header.nal_unit_type;
            if header.temporal_id() > self.target.highest_tid()
                || (header.nuh_layer_id != self.layer && !nal.unconstrained_layer())
                || (picture.is_none() && matches!(kind, VvcNaluType::AudNut | VvcNaluType::OpiNut))
            {
                continue;
            }
            let Some(item) = self
                .rewrite()
                .transform(nal, source, picture == Some(true))?
            else {
                continue;
            };
            bytes += item.0.encoded_len();
            check_au_size(output.len() + 1, bytes)?;
            output.push(item);
        }
        Ok(output)
    }

    /// Determine whether the AU keeps a picture, and if so whether that
    /// picture makes it an IRAP/GDR AU. In particular, a mixed picture with
    /// one IDR slice is not an IRAP picture.
    fn picture<T>(
        &self,
        units: &[(VvcNalUnit, T)],
        mut profiles: Option<DciProfiles>,
    ) -> VvcCodecResult<Option<bool>> {
        check_au_size(units.len(), 0)?;
        let mut size = 0;
        let mut previous: Option<VvcNaluHeader> = None;
        let mut all_irap = true;
        let mut uniform = true;
        let mut actual_layers = 0;
        let mut pending_ph = None;
        let mut pending_prefix = None;
        let mut refresh = None;
        let mut sei = PuSei::default();
        let layers = self
            .observed
            .iter()
            .enumerate()
            .filter(|(_, tids)| **tids != 0)
            .fold(0, |mask, (i, _)| mask | (1u64 << i));
        let cvs = self
            .cvs_layers
            .or_else(|| layers.is_power_of_two().then_some(layers));
        // The typed physical-AU path already checked these declarations.
        // With only an external boundary, check what the headers prove.
        let mut first_dci = None;
        let mut header_limits = None;
        if let Some(profiles) = &mut profiles {
            // A global layer census can straddle CVSs. Do not assume
            // all its layers have VCL in this CVS.
            profiles.begin_au(
                Some(cvs.unwrap_or_default()),
                &self.timing_ols,
                Default::default(),
            );
        }
        let mut contents = AuSei::for_source(
            cvs.unwrap_or(layers),
            0,
            self.same_timing,
            &self.timing_ols,
            cvs,
        );
        for (index, (nal, _)) in units.iter().enumerate() {
            size += nal.encoded_len();
            check_au_size(units.len(), size)?;
            if nal.must_discard() {
                continue;
            }
            nal.validate_ols_count(self.timing_ols.count())?;
            let h = nal.header();
            if h.nal_unit_type == VvcNaluType::VpsNut
                && let Some(vps) = &self.vps
                && nal.parameter_set_id() == vps.parameter_set_id()
                && nal.payload() != vps.payload()
            {
                return Err(VvcCodecError::picture(
                    "active VPS changed during extraction",
                ));
            }
            if nal.picture_header().is_some() && pending_ph.replace(h.nuh_layer_id).is_some() {
                return Err(VvcCodecError::picture(
                    "duplicate picture header in input AU",
                ));
            }
            if !h.nal_unit_type.is_vcl() {
                if let Some(profiles) = &mut profiles {
                    if h.nal_unit_type == VvcNaluType::DciNut {
                        first_dci.get_or_insert(nal);
                    }
                    // Without a VPS, the plan proves APS retention through
                    // the selected Htid but cannot identify the active SPS.
                    profiles.observe_with(
                        &self.timing_ols,
                        nal,
                        self.vps.is_none().then_some((
                            self.layer,
                            self.target.highest_tid(),
                            false,
                        )),
                        Bytes::clone,
                    )?;
                }
                // §§3.10, D.2.2 apply before §C.6 can remove either side.
                if matches!(nal.syntax(), VvcSyntax::Sei(_)) {
                    contents.observe_fields(nal, (index, index), |_, _| {})?;
                    if h.nal_unit_type.requires_preceding_vcl() {
                        let vcl = previous.ok_or_else(|| {
                            VvcCodecError::picture("suffix SEI without preceding VCL")
                        })?;
                        check_non_vcl_header(nal, vcl.nuh_layer_id, vcl.temporal_id())?;
                        sei.observe(units, index)?;
                    } else {
                        pending_prefix.get_or_insert(index);
                    }
                }
                continue;
            }
            all_irap &= h.nal_unit_type.is_irap();
            if let Some(old) = previous
                && old.nal_unit_type != h.nal_unit_type
            {
                uniform = false;
                if old.nuh_layer_id == h.nuh_layer_id {
                    if old.nal_unit_type.is_irap() && h.nal_unit_type.is_irap() {
                        return Err(VvcCodecError::picture(
                            "invalid combination of subpicture NAL types",
                        ));
                    }
                    if profiles.is_some() {
                        self.header_limits.check_mixed(h, old.nal_unit_type)?;
                    }
                }
            }
            contents.observe_vcl(h, false);
            let layer = h.nuh_layer_id;
            actual_layers |= bit(layer);
            if self.observed[usize::from(layer.get())] & (1 << h.temporal_id()) == 0 {
                return Err(VvcCodecError::picture(
                    "VCL header not covered by input index",
                ));
            }
            if previous.is_some_and(|old| old.temporal_id() != h.temporal_id()) {
                return Err(VvcCodecError::picture(
                    "different VCL temporal IDs in input AU",
                ));
            }
            let prior = previous.replace(h);
            let previous_layer = prior.map(|vcl| vcl.nuh_layer_id.get());
            if let Some(ph_layer) = pending_ph.take() {
                if ph_layer != layer || previous_layer.is_some_and(|old| old >= layer.get()) {
                    return Err(VvcCodecError::picture(
                        "invalid picture layer order in input AU",
                    ));
                }
                if profiles.is_some() {
                    header_limits = Some(self.header_limits.picture(&self.timing_ols, h));
                }
                sei = PuSei::default();
            } else if previous_layer != Some(layer.get()) {
                return Err(VvcCodecError::picture("missing picture header in input AU"));
            }
            if let (Some(checks), Some(profiles)) = (&header_limits, &mut profiles) {
                let same_pu = prior.filter(|vcl| vcl.nuh_layer_id == layer);
                let evidence = checks.check(
                    h.nal_unit_type,
                    nal.picture_header().is_some(),
                    same_pu.map(|vcl| vcl.nal_unit_type),
                )?;
                // A raw VCL header cannot prove GDR recovery or SPS usage.
                profiles.check_slice(
                    &self.timing_ols,
                    nal,
                    same_pu.is_none().then_some(1),
                    false,
                    evidence,
                )?;
            }
            // A prefix between slices belongs to this PU; one preceding
            // a new PH does not. Only the next VCL resolves the boundary.
            if let Some(first) = pending_prefix.take() {
                for i in first..index {
                    let prefix = &units[i].0;
                    if !prefix.must_discard()
                        && prefix.header().nal_unit_type == VvcNaluType::PrefixSeiNut
                    {
                        check_non_vcl_header(prefix, layer, h.temporal_id())?;
                        sei.observe(units, i)?;
                    }
                }
            }
            // §§3.58, 3.72, 7.4.3.8. An IRAP need not be flagged in
            // the PH. A mixed IRAP/TRAIL picture is never an IRAP.
            if layer == self.layer && h.temporal_id() <= self.target.highest_tid() {
                let kind = h.nal_unit_type;
                refresh = Some(
                    refresh.unwrap_or(true) && (kind.is_irap() || kind == VvcNaluType::GdrNut),
                );
            }
        }
        let Some(last) = previous.filter(|_| pending_ph.is_none() && pending_prefix.is_none())
        else {
            return Err(VvcCodecError::picture("incomplete input AU"));
        };
        if let Some(dci) = first_dci {
            check_non_vcl_header(dci, last.nuh_layer_id, last.temporal_id())?;
        }
        // §§3.36, 3.56, 3.71 and 7.4.2.2. An IDR PU in a sparse AU
        // can start a CLVS without proving a new CVS. Without the CVSS
        // mask, only coverage of every surveyed layer proves completeness.
        let complete = actual_layers == cvs.unwrap_or(layers);
        if complete && all_irap && !uniform {
            return Err(VvcCodecError::picture(
                "different NAL types in a refresh AU",
            ));
        }
        let all_idr = uniform && last.nal_unit_type.is_idr();
        let starts = complete && all_idr;
        let source_refresh =
            complete && (all_irap || (uniform && last.nal_unit_type == VvcNaluType::GdrNut));
        contents.drap.check_whole().map_err(|(_, error)| error)?;
        contents
            .check_signed_content(
                units,
                starts,
                source_refresh,
                self.vps.as_ref(),
                None,
                false,
            )
            .map_err(|(_, error)| error)?;
        contents.check_packed(units).map_err(|(_, error)| error)?;
        contents
            .check_face(if all_idr { actual_layers } else { 0 })
            .map_err(|(_, error)| error)?;
        contents
            .check_neural(actual_layers)
            .map_err(|(_, error)| error)?;
        contents
            .check_processing(actual_layers)
            .map_err(|(_, error)| error)?;
        // This stand-alone entry has one source AU. Check its declarations
        // before dropping any NAL. The splitter owns the cross-AU history.
        CvsDeclarations::from_au(
            units,
            starts,
            actual_layers,
            None,
            &mut ActivePictures::Unbound,
        )
        .map_err(|(_, e)| e)?;
        Ok(refresh)
    }
}

impl VvcNalRewrite {
    pub fn apply(self, nal: &VvcNalUnit) -> VvcCodecResult<VvcNalUnit> {
        match self.transform(nal.clone(), (), true)? {
            Some((
                rewritten,
                VvcExtractionSource::Rewritten(_) | VvcExtractionSource::Promoted(..),
            )) => Ok(rewritten),
            _ => Err(VvcCodecError::picture(
                "NAL does not match recorded OLS rewrite",
            )),
        }
    }

    fn transform<T>(
        self,
        nal: VvcNalUnit,
        source: T,
        refresh: bool,
    ) -> VvcCodecResult<Option<(VvcNalUnit, VvcExtractionSource<T>)>> {
        let header = nal.header();
        let output = match nal.syntax() {
            VvcSyntax::Opi(opi)
                if opi.opi_ols_idx != Some(self.target.ols_index().into())
                    || opi.opi_htid_plus1 != Some(self.target.htid_plus1()) =>
            {
                (
                    self.target
                        .encode_opi(nal.header(), opi.opi_extension_flag.then_some(&nal))?,
                    VvcExtractionSource::Rewritten(source),
                )
            }
            VvcSyntax::Aud(aud) if refresh && !aud.aud_irap_or_gdr_flag => (
                aud_nal(header, true, aud.aud_pic_type)?,
                VvcExtractionSource::Rewritten(source),
            ),
            VvcSyntax::Sei(messages) => {
                let mut layers = [0; LAYERS];
                let mut remaining = self.layers;
                let mut n = 0;
                while remaining != 0 {
                    layers[n] = remaining.trailing_zeros() as u8;
                    n += 1;
                    remaining &= remaining - 1;
                }
                match messages.extract_ols(
                    nal.payload(),
                    header.nuh_layer_id.get(),
                    usize::from(self.target.ols_index()),
                    &layers[..n],
                    self.removes_layers,
                    self.same_timing,
                )? {
                    None => return Ok(None),
                    Some(VvcSeiProjection::Original(_)) => {
                        (nal, VvcExtractionSource::Original(source))
                    }
                    Some(VvcSeiProjection::Promoted { ebsp, origins }) => (
                        VvcNalUnit::try_new(header, Bytes::from(ebsp))?,
                        VvcExtractionSource::Promoted(source, origins),
                    ),
                }
            }
            _ => (nal, VvcExtractionSource::Original(source)),
        };
        Ok(Some(output))
    }
}

impl VvcOperatingPoint {
    pub(super) fn encode_opi(
        self,
        header: VvcNaluHeader,
        extension: Option<&VvcNalUnit>,
    ) -> VvcCodecResult<VvcNalUnit> {
        let mut writer = MsbBitWriter::new();
        writer.write_bit(true);
        writer.write_bit(true);
        writer.write_ue(self.ols_index().into())?;
        writer.write_bits(3, self.htid_plus1().into())?;
        writer.write_bit(extension.is_some());
        if let Some(nal) = extension {
            // Preserve future opi_extension_data_flag bits, then regenerate
            // alignment and EPBs at their new physical positions.
            let mut source = OwnedRbspBitReader::new(nal.payload().as_ref());
            source.skip_bits(source.remaining_rbsp_bits()? - nal.unparsed_rbsp_bits())?;
            let mut remaining = source
                .rbsp_data_bits()?
                .ok_or_else(|| VvcCodecError::picture("missing OPI stop bit"))?;
            while remaining != 0 {
                let width = remaining.min(u64::BITS);
                writer.write_bits(width, source.read_bits(width)?)?;
                remaining -= width;
            }
        }
        writer.write_rbsp_trailing_bits();
        VvcNalUnit::try_new(header, writer.into_ebsp_bytes())
    }
}
