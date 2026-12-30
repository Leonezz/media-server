//! Physical Annex B indexing stays independent of the §C.6 stream selected
//! for playback. Only OLS decisions and original SubUnitIds enter the index.
use super::vvc_metadata::{History, Snapshots, Sources};
use super::{
    AnalyzerResult, AssemblyIndex, ByteSource, FrameAssembly, FrameKind, FrameSyntax,
    IndexObserver, IndexPhase, IngestDraft, PictureLayer, PictureOutput, Range, SnapshotVec,
    SubUnit, SubUnitId, VvcAccessUnitAssembler, VvcAnnexB, VvcConfig, VvcLayeredReferenceTracker,
    VvcNalUnit, VvcOpiSource, VvcOrigin, VvcOrigins, VvcParameter, VvcRandomAccess,
    VvcReferenceTracker, commit_vvc_group, dimensions, find_annexb_nalu_ranges, missing_vvc_zero,
    unresolved,
};
use codec_vvc::{
    VvcCodecError, VvcCodecResult, VvcNaluHeader,
    access::{
        VvcAccessUnitSplitter, VvcExtractionSource, VvcLayerSurvey, VvcLayeredAccessUnit,
        VvcLayeredAccessUnitAssembler, VvcNalRewrite, VvcOlsSelection, VvcPhysicalAccessUnit,
    },
};
use std::sync::Arc;
use wire_codec::WireDecode;
use yams_diagnostics::ResultExt;

/// Replay action for a physical NAL in the selected sub-bitstream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VvcProjection {
    #[default]
    Original,
    Excluded,
    Rewritten(VvcNalRewrite),
}

pub(super) struct Projection<'a> {
    source: &'a ByteSource,
    survey: VvcLayerSurvey,
    requested: Option<crate::VvcOperatingPoint>,
    splitter: VvcAccessUnitSplitter<SubUnitId>,
    opi: VvcOpiSource,
    mask_sources: std::collections::BTreeMap<u8, SubUnitId>,
    selected: Option<Selected>,
    metadata: History,
    // Only coordinates are retained. A later CVS can select a layer that
    // first announced its parameter sets while another OLS was in use.
    history: std::collections::BTreeMap<(VvcParameter, u8, u8), SubUnitId>,
}

enum Physical<'a> {
    Before(&'a VvcNalUnit),
    Push(VvcNalUnit, SubUnitId),
    Finish,
}

impl<'a> Projection<'a> {
    /// §C.6 step 9 refers to the entire input. An implicit-VPS first CVS
    /// does not rule out additional layers in a later CVS (§7.4.3.4).
    pub(super) fn probe(
        source: &'a ByteSource,
        observer: &mut dyn IndexObserver,
        requested: Option<crate::VvcOperatingPoint>,
    ) -> AnalyzerResult<Option<Self>> {
        let data = source.as_slice();
        let mut survey = VvcLayerSurvey::default();
        for (_, payload) in find_annexb_nalu_ranges(data) {
            // The census has not committed any records. Keep progress at
            // the first byte while still checking cancellation on every NAL.
            observer.checkpoint(IndexPhase::Reading {
                offset: 0,
                bytes: data.len(),
            })?;
            let Ok(header) = VvcNaluHeader::from_prefix(&data[payload]) else {
                // The ordinary record pass retains the malformed NAL with
                // its exact diagnostic and breaks assembly continuity.
                continue;
            };
            survey.observe(header);
        }
        Ok(
            (requested.is_some() || survey.is_multilayer()).then(|| Self {
                source,
                survey,
                requested,
                splitter: VvcAccessUnitSplitter::default(),
                opi: VvcOpiSource::default(),
                mask_sources: Default::default(),
                selected: None,
                metadata: History::default(),
                history: Default::default(),
            }),
        )
    }

    pub(super) fn record(&mut self, draft: &mut IngestDraft) -> AnalyzerResult<()> {
        // The first NAL beyond EOB closes the selected reader and owns
        // the diagnostic. Preserve later physical records without guessing
        // a new bitstream or producing a cascade of follow-up errors.
        if self.splitter.has_ended() && self.selected.is_none() {
            return Ok(());
        }
        let frame = draft.frames.last().expect("indexed NAL record");
        if frame.is_corrupted || frame.sub_units.is_empty() {
            self.close(draft);
            return Ok(());
        }
        let id = frame.sub_units[0];
        let bytes = self.source.slice_bytes(frame.payload_range.clone())?;
        let nal = match VvcNalUnit::decode_exact(bytes) {
            Ok(nal) => nal,
            Err(error) => {
                self.close(draft);
                unresolved(draft, id, &error);
                return Ok(());
            }
        };
        self.split(draft, Physical::Before(&nal))?;
        self.split(draft, Physical::Push(nal, id))
    }

    fn split(&mut self, draft: &mut IngestDraft, step: Physical<'_>) -> AnalyzerResult<()> {
        let mut at = None;
        let source = |&id: &SubUnitId| at = Some(id);
        let mut broken = false;
        let previous = |error| {
            if let VvcCodecError::MaskSampleWidth { primary, .. } = error {
                let Some(&id) = self.mask_sources.get(&primary) else {
                    return Err(error);
                };
                unresolved(draft, id, &error);
            } else {
                self.opi.confirm(draft, error)?;
            }
            broken = true;
            Ok(())
        };
        let mut terminal = None;
        let end = |source: Option<&SubUnitId>| terminal = Some(source.copied());
        let result = match step {
            Physical::Before(nal) => self.splitter.finish_before_tracked(nal, source, previous),
            Physical::Push(nal, id) => self.splitter.push_tracked(nal, id, source, previous, end),
            Physical::Finish => self.splitter.finish_tracked(source, previous, end),
        };
        match result {
            Ok(Some(group)) => {
                if group.starts_cvs() {
                    self.mask_sources.clear();
                }
                self.mask_sources.extend(
                    group
                        .mask_precision_sources()
                        .map(|(id, &source)| (id, source)),
                );
                self.opi.observe(group.pending_opi_source());
                self.process(draft, group, broken)?;
            }
            Ok(None) => (),
            Err(error) => {
                let at = terminal
                    .and_then(|source| match error {
                        VvcCodecError::MaskSampleWidth { primary, .. } => {
                            source.or_else(|| self.mask_sources.get(&primary).copied())
                        }
                        _ => self.opi.0.or(source),
                    })
                    .or(at);
                self.close(draft);
                if let Some(at) = at {
                    unresolved(draft, at, &error);
                }
            }
        }
        Ok(())
    }

    fn process(
        &mut self,
        draft: &mut IngestDraft,
        physical: VvcPhysicalAccessUnit<SubUnitId>,
        previous_conflict: bool,
    ) -> AnalyzerResult<()> {
        let group = physical.units();
        let mut invalid = false;
        for (i, (nal, id)) in group.iter().enumerate() {
            let record = draft.sub_units[id.0 as usize].frame_id;
            let frame = &draft.frames[record.0 as usize];
            if frame.payload_range.start - frame.byte_range.start
                < VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
                && nal.header().requires_zero_byte(i == 0)
            {
                missing_vvc_zero(draft, *id);
                invalid = true;
            }
        }
        if invalid {
            self.metadata = History::default();
            self.close_selected(draft);
            self.history.clear();
            return Ok(());
        }
        draft.container_configs.video_assembly.bind_vvc_sei(
            group.iter().map(|u| u.1),
            |i| physical.timing(i),
            |i| physical.face_video_context(i),
        );
        // The physical splitter accepted these declarations independently
        // of whether this AU can be selected for reconstruction.
        let snapshots = self.metadata.physical(&physical);
        let id = group
            .iter()
            .find(|(n, _)| n.header().nal_unit_type.is_vcl())
            .map_or(group[0].1, |(_, id)| *id);
        if physical.starts_cvs() || self.selected.is_none() {
            let previous = self.selected.as_ref().map(|s| s.plan.operating_point());
            let plan = self.survey.select_ols(&physical, self.requested, previous);
            let plan = if self.requested.is_some() {
                plan.diagnose(crate::AnalyzerError::RecordingSample)?
            } else {
                match plan {
                    Ok(plan) => plan,
                    Err(error) => {
                        self.close_selected(draft);
                        self.history.clear();
                        unresolved(draft, id, &error);
                        return Ok(());
                    }
                }
            };
            if !previous_conflict
                && let Some(selected) = self.selected.as_mut()
                && selected.plan.same_target(&plan)
            {
                // A projected PU may fail only when the next AUD arrives.
                // Validate it before giving that AUD to the old reader so
                // a complete, self-contained CVSS can still restart.
                let mut at = id;
                if let Err(error) = selected.finish_before(draft, &group[0].0, &mut at) {
                    unresolved(draft, at, &error);
                    self.history.clear();
                    self.selected = Some(self.restore(draft, plan)?);
                } else {
                    selected.plan = plan;
                }
            } else {
                // §C.5.2.2. A selection change rebuilds the reader and
                // reference history. Only a complete preceding selection
                // can pass on pending output and proven suffix origins.
                let prior = self.selected.take().and_then(|s| s.finish(draft));
                if prior.is_none() {
                    self.history.clear();
                }
                let mut selected = self.restore(draft, plan)?;
                // A confirmed OPI conflict preserves known physical slots
                // but breaks pending output, DPB and replay continuity.
                if !previous_conflict && let Some(prior) = prior {
                    selected.inherit(prior);
                }
                self.selected = Some(selected);
            }
        }
        for (nal, tag) in group {
            if !nal.must_discard()
                && let Some(key) = VvcParameter::key(nal)
            {
                let h = nal.header();
                self.history
                    .insert((key, h.nuh_layer_id.get(), h.temporal_id()), *tag);
            }
        }
        let mut at = id;
        if let Err(error) = self
            .selected
            .as_mut()
            .expect("selected OLS")
            .push(draft, physical, &mut at, snapshots)
        {
            self.close_selected(draft);
            self.history.clear();
            unresolved(draft, at, &error);
        }
        Ok(())
    }

    fn close(&mut self, draft: &mut IngestDraft) {
        self.close_selected(draft);
        self.history.clear();
        self.opi = VvcOpiSource::default();
        self.mask_sources.clear();
        self.metadata = History::default();
        if !self.splitter.has_ended() {
            self.splitter = VvcAccessUnitSplitter::default();
        }
    }

    fn restore(&self, draft: &IngestDraft, plan: VvcOlsSelection) -> AnalyzerResult<Selected> {
        use std::collections::BTreeMap;
        let mut origins = VvcOrigins::default();
        let mut slots = BTreeMap::new();
        for ((key, _, tid), &id) in &self.history {
            if *tid > plan.operating_point().highest_tid() {
                continue;
            }
            // §C.6 removes higher temporal sublayers first. A later removed
            // version of the same slot cannot mask an earlier kept one.
            let unit = &draft.sub_units[id.0 as usize];
            let data = &self.source.as_slice()[unit.byte_range.clone()];
            let header =
                VvcNaluHeader::from_prefix(data).diagnose(crate::AnalyzerError::RecordingSample)?;
            if plan.includes_parameter(header) {
                let value = slots.entry(key).or_insert(id);
                *value = (*value).max(id);
            }
        }
        let mut remaining = VvcConfig::MAX_PARAMETER_BYTES;
        let mut nals = Vec::with_capacity(slots.len());
        for (key, id) in slots {
            let unit = &draft.sub_units[id.0 as usize];
            remaining = remaining
                .checked_sub(unit.byte_range.len())
                .ok_or_else(|| {
                    crate::AnalyzerError::InvalidRange(
                        "VVC parameter sets exceed the byte budget".into(),
                    )
                })?;
            let bytes = self.source.slice_bytes(unit.byte_range.clone())?;
            nals.push(
                VvcNalUnit::decode_exact(bytes).diagnose(crate::AnalyzerError::RecordingSample)?,
            );
            origins.positions.insert(key.clone(), VvcOrigin::Unit(id));
        }
        Selected::new(plan, origins, &nals, self.survey)
            .diagnose(crate::AnalyzerError::RecordingSample)
    }

    fn close_selected(&mut self, draft: &mut IngestDraft) {
        if let Some(selected) = self.selected.take() {
            selected.finish(draft);
        }
    }

    pub(super) fn finish(mut self, draft: &mut IngestDraft) -> AnalyzerResult<()> {
        self.split(draft, Physical::Finish)?;
        self.close(draft);
        if self.requested.is_some() && draft.container_configs.video_assembly.frames.is_empty() {
            return Err(crate::AnalyzerError::InvalidRange(
                "no complete picture for the requested VVC operating point".into(),
            ));
        }
        Ok(())
    }
}

struct Selected {
    plan: VvcOlsSelection,
    reader: Reader,
    origins: VvcOrigins,
}

enum Reader {
    Independent {
        reader: Box<VvcAccessUnitAssembler<SubUnitId>>,
        pending: Option<Range<usize>>,
    },
    Layered(Box<Layered>),
}

struct Layered {
    survey: Arc<VvcLayerSurvey>,
    reader: VvcLayeredAccessUnitAssembler<SubUnitId>,
    tracker: VvcLayeredReferenceTracker,
    // At least one retained NAL per range. The splitter bounds this queue
    // even when a projected prefix survives several discarded pictures.
    pending: std::collections::VecDeque<Range<usize>>,
}

impl Layered {
    fn commit(
        &mut self,
        draft: &mut IngestDraft,
        origins: &mut VvcOrigins,
        au: VvcLayeredAccessUnit<SubUnitId>,
    ) -> VvcCodecResult<()> {
        let invalid = || VvcCodecError::InvalidPicture {
            reason: "VVC picture does not match physical OLS sources",
        };
        let start = self.pending.front().ok_or_else(invalid)?.start;
        let last = au.units().last().ok_or_else(invalid)?.1.0 as usize;
        let end = loop {
            let group = self.pending.pop_front().ok_or_else(invalid)?;
            if group.contains(&last) {
                break group.end;
            }
            if group.start > last {
                return Err(invalid());
            }
        };
        if origins
            .position
            .as_ref()
            .is_some_and(|previous| !au.follows(previous))
        {
            return Err(invalid());
        }
        // APS updates after a PU's first VCL may be used by later PUs in
        // this AU. Take each snapshot before processing that PU's suffix.
        let mut restart = None;
        let mut snapshots = Vec::with_capacity(au.pictures().len());
        for pu in au.pictures() {
            let i = pu
                .units()
                .iter()
                .position(|(n, _)| n.header().nal_unit_type.is_vcl())
                .ok_or_else(invalid)?;
            let (prefix, rest) = pu.units().split_at(i);
            origins.observe(prefix, |i| prefix[i].1);
            if au.starts_cvs() && snapshots.is_empty() {
                restart = Some(origins.positions.clone());
            }
            let Sources::Projected(pending) = &mut origins.sei else {
                return Err(invalid());
            };
            let mut metadata = pending.pictures.remove(&rest[0].1);
            let origin = |(i, offset): (usize, u32)| pending.origin(au.units()[i].1, offset);
            super::vvc_metadata::select_updates(
                &mut metadata,
                pu.colour_transforms(),
                super::vvc_metadata::Updates::capture(
                    pu.text_description_updates(),
                    pu.processing_updates(),
                    pu.neural_updates(),
                    pu.signed_content_updates(),
                    pu.face_video_updates(),
                    (
                        pu.parameter_sets_inclusion(),
                        au.picture_hash_components(pu.layer_id()),
                    ),
                    origin,
                ),
                origin,
            );
            let selected = super::vvc_metadata::SelectedSequence::new(
                pu.alternative_transfer()
                    .map(|state| super::vvc_metadata::VvcPresentation {
                        state,
                        source: pu.alternative_transfer_update().and_then(origin),
                    }),
                pu.shutter_interval()
                    .map(|state| super::vvc_metadata::VvcPresentation {
                        state,
                        source: pu.shutter_interval_update().and_then(origin),
                    }),
                pu.content_colour_volume_update()
                    .map(|_| pu.content_colour_volume_status()),
                pu.lighting(),
                origin,
            );
            origins.attach_vui(pu.config(), &mut metadata);
            snapshots.push((
                metadata,
                selected,
                origins.selected(pu.config()).ok_or_else(invalid)?,
            ));
            origins.observe(rest, |i| rest[i].1);
        }
        let index = &mut draft.container_configs.video_assembly;
        let frames = index
            .attach_vvc_layered(&draft.sub_units, start..end, &au)
            .ok_or_else(invalid)?;
        let mut size = None;
        for ((i, pu), (source, selected, snapshot)) in
            frames.clone().zip(au.pictures()).zip(snapshots)
        {
            let frame = &mut index.frames[i];
            let FrameSyntax::Vvc {
                parameters,
                metadata,
                ..
            } = &mut frame.syntax
            else {
                unreachable!()
            };
            *parameters = Some(snapshot);
            *metadata = source;
            draft.frames[frame.record.0 as usize].kind =
                if pu.is_independent_layer() && pu.random_access() == VvcRandomAccess::Idr {
                    FrameKind::VideoKey
                } else {
                    FrameKind::VideoDelta
                };
            if pu.is_output_layer() {
                size = frame.display_size;
            }
            origins
                .sequence
                .attach(pu.layer_id(), &mut index.frames, i, selected);
        }
        origins.position = Some(au.position());
        let first = index.frames[frames.start].record;
        let Sources::Projected(pending) = &mut origins.sei else {
            return Err(invalid());
        };
        let order = index.bind_vvc_layered_output(&mut self.tracker, frames, &au, pending);
        // A replay may enter this CVSS from an earlier suffix producer.
        // Retain the actual selection even when it is not a cold anchor.
        if let Some(slots) = restart
            && index.vvc_references.replay_start(first).is_some()
        {
            index.vvc_layered.insert(first, Arc::clone(&self.survey));
            if slots
                .values()
                .any(|source| matches!(source, VvcOrigin::Unit(id) if (id.0 as usize) < start))
            {
                index.vvc_restarts.insert(first, slots);
            }
        } else if au.starts_cvs()
            && let Some(caps) = draft.container_configs.video_track.as_deref_mut()
        {
            // Keep syntax, physical origins and reference queries even
            // when the chosen OLS cannot be reconstructed.
            caps.reason = Some(crate::TrackCapabilityReason::PreviewLimit(
                analyzer_core::model::PreviewLimit::new(
                    analyzer_core::Key::literal("vvc_multilayer_ols"),
                    order.as_ref().ok().and_then(Option::as_ref).map_or_else(
                        || {
                            "VVC preview cannot reconstruct this multi-layer output layer set"
                                .to_owned()
                        },
                        |error| error.to_string(),
                    ),
                ),
            ));
        }
        if let Err(failure) = order {
            failure.report(draft);
        }
        dimensions(draft, size);
        Ok(())
    }
}

impl FrameAssembly {
    /// A replayed PU must still belong to the original layer, selection
    /// and physical PH/VCL range. Equal POCs across layers are expected.
    pub fn matches_vvc_picture_unit(
        &self,
        units: &SnapshotVec<SubUnit>,
        pu: &codec_vvc::access::VvcPictureUnit<'_, SubUnitId>,
        target: crate::VvcOperatingPoint,
    ) -> bool {
        let FrameSyntax::Vvc {
            layer,
            poc_lsb,
            poc,
            access,
            output_flag,
            operating_point,
            ..
        } = self.syntax
        else {
            return false;
        };
        let nals = pu.units();
        operating_point == target
            && layer.spatial == pu.layer_id().get()
            && layer.temporal == pu.temporal_id()
            && layer.extended.is_none()
            && poc == Some(pu.poc())
            && poc_lsb == pu.picture_header().ph_pic_order_cnt_lsb
            && output_flag == pu.picture_header().ph_pic_output_flag
            && access == pu.random_access()
            && self.display_size == Some((pu.config().width(), pu.config().height()))
            && AssemblyIndex::vvc_picture_bounds(units, nals, |i| nals[i].1)
                .is_some_and(|(record, coded)| record == self.record && coded == self.coded)
    }
}

impl AssemblyIndex {
    // Validate the entire physical AU before appending any of its pictures.
    // The common group retains skipped NALs for lossless export, whereas
    // each coded interval is specific to exactly one layer.
    fn attach_vvc_layered(
        &mut self,
        units: &SnapshotVec<SubUnit>,
        group: Range<usize>,
        au: &VvcLayeredAccessUnit<SubUnitId>,
    ) -> Option<Range<usize>> {
        let discarded = self.validate_vvc_group(units, &group, au.units(), |i| au.units()[i].1)?;
        let mut previous = self.frames.last().map(|f| f.record);
        let mut pictures = Vec::with_capacity(au.pictures().len());
        for pu in au.pictures() {
            let (record, coded) = Self::vvc_picture_bounds(units, pu.units(), |i| pu.units()[i].1)?;
            // References are keyed by the physical VCL record. A grouped
            // Annex B picture must own a distinct record in decoding order.
            if previous.replace(record).is_some_and(|id| id >= record) {
                return None;
            }
            let ph = pu.picture_header();
            pictures.push(FrameAssembly {
                record,
                group: group.clone(),
                coded,
                display_size: Some((pu.config().width(), pu.config().height())),
                reconstruction_supported: false,
                syntax: FrameSyntax::Vvc {
                    access: pu.random_access(),
                    operating_point: au.operating_point(),
                    layer: PictureLayer {
                        temporal: pu.temporal_id(),
                        spatial: pu.layer_id().get(),
                        extended: None,
                    },
                    poc_lsb: ph.ph_pic_order_cnt_lsb,
                    poc: None,
                    output_flag: ph.ph_pic_output_flag,
                    output: if !pu.is_output_layer() || ph.ph_pic_output_flag == Some(false) {
                        PictureOutput::Hidden
                    } else {
                        PictureOutput::Unknown
                    },
                    parameters: None,
                    declaration: None,
                    metadata: None,
                },
            });
        }
        let start = self.frames.len();
        self.vvc_discarded.extend(discarded);
        for frame in pictures {
            self.frames.push(frame);
        }
        Some(start..self.frames.len())
    }
}

impl Selected {
    fn inherit(&mut self, previous: Self) {
        let old = &previous.origins.positions;
        let new = &self.origins.positions;
        let kept = |kind, id| {
            let slot = VvcParameter::Aps(kind, id);
            matches!(old.get(&slot), Some(VvcOrigin::Unit(_))) && old.get(&slot) == new.get(&slot)
        };
        if let (VvcOlsSelection::Independent(before), VvcOlsSelection::Independent(after)) =
            (&previous.plan, &self.plan)
            && before.layer_id() == after.layer_id()
        {
            self.origins.references = previous.origins.references.continue_layer(kept);
            return;
        }
        let prior = match previous.reader {
            Reader::Independent { .. } => previous.origins.references.into_pending_output(),
            Reader::Layered(layered) => {
                if let Reader::Layered(next) = &mut self.reader {
                    next.tracker = layered.tracker.reselect(kept);
                    return;
                }
                layered.tracker.into_pending_output()
            }
        };
        match &mut self.reader {
            Reader::Independent { .. } => {
                self.origins.references = VvcReferenceTracker::after_switch(prior);
            }
            Reader::Layered(layered) => {
                layered.tracker = VvcLayeredReferenceTracker::after_switch(prior);
            }
        }
    }

    fn new(
        plan: VvcOlsSelection,
        origins: VvcOrigins,
        sets: &[VvcNalUnit],
        survey: VvcLayerSurvey,
    ) -> VvcCodecResult<Self> {
        let reader = match &plan {
            VvcOlsSelection::Independent(p) => Reader::Independent {
                reader: Box::new(
                    VvcAccessUnitAssembler::try_with_parameter_sets(sets)?
                        .with_operating_point(p.operating_point()),
                ),
                pending: None,
            },
            VvcOlsSelection::Layered(p) => Reader::Layered(Box::new(Layered {
                survey: Arc::new(survey),
                reader: VvcLayeredAccessUnitAssembler::try_with_parameter_sets(p.clone(), sets)?,
                tracker: VvcLayeredReferenceTracker::default(),
                pending: Default::default(),
            })),
        };
        Ok(Self {
            plan,
            reader,
            origins: VvcOrigins {
                sei: Sources::Projected(Default::default()),
                ..origins
            },
        })
    }

    fn finish_before(
        &mut self,
        draft: &mut IngestDraft,
        next: &VvcNalUnit,
        at: &mut SubUnitId,
    ) -> VvcCodecResult<()> {
        match &mut self.reader {
            Reader::Independent { reader, pending } => {
                if let Some(previous) = pending {
                    *at = SubUnitId((previous.end - 1) as u32);
                }
                if let Some(au) =
                    reader.finish_before_tracked(next, |&source| *at = source, Err, |_| {})?
                {
                    let previous = pending.take().expect("projected AU origin");
                    commit_vvc_group(draft, au, previous, &mut self.origins);
                }
            }
            Reader::Layered(layered) => {
                if let Some(au) = layered
                    .reader
                    .finish_before_tracked(next, |&source| *at = source)?
                {
                    layered.commit(draft, &mut self.origins, au)?;
                }
            }
        }
        Ok(())
    }

    fn push(
        &mut self,
        draft: &mut IngestDraft,
        physical: VvcPhysicalAccessUnit<SubUnitId>,
        at: &mut SubUnitId,
        mut snapshots: Snapshots,
    ) -> VvcCodecResult<()> {
        let group = physical.units();
        let start = group[0].1.0 as usize;
        let end = group[group.len() - 1].1.0 as usize + 1;
        let units = self.plan.extract_au(physical)?;
        let mut kept = units
            .iter()
            .map(|(_, source)| *source.original())
            .peekable();
        for i in start..end {
            let id = SubUnitId(i as u32);
            if kept.next_if_eq(&id).is_none() {
                draft
                    .container_configs
                    .video_assembly
                    .vvc_projection
                    .insert(id, VvcProjection::Excluded);
                let unit = &mut draft.sub_units[i];
                let point = self.plan.operating_point();
                unit.label.push_str(&format!(
                    " (excluded from OLS {} T{})",
                    point.ols_index(),
                    point.highest_tid()
                ));
                let frame = &mut draft.frames[unit.frame_id.0 as usize];
                frame.summary.clone_from(&unit.label);
                draft.packets[frame.index].summary.clone_from(&unit.label);
            }
        }
        if !units.is_empty()
            && let Reader::Layered(layered) = &mut self.reader
        {
            layered.pending.push_back(start..end);
        }
        for (nal, source) in units {
            let id = *source.original();
            *at = id;
            if !matches!(source, VvcExtractionSource::Original(_)) {
                draft
                    .container_configs
                    .video_assembly
                    .vvc_projection
                    .insert(id, VvcProjection::Rewritten(self.plan.rewrite()));
            }
            self.finish_before(draft, &nal, at)?;
            *at = id;
            if let Sources::Projected(pending) = &mut self.origins.sei {
                if let VvcExtractionSource::Promoted(_, origins) = source {
                    pending.promotions.insert(id, origins);
                }
                if let Some(metadata) = snapshots.remove(&id) {
                    pending.pictures.insert(id, metadata);
                }
            }
            match &mut self.reader {
                Reader::Independent { reader, pending } => {
                    // A projected AU may keep its PPS, APS or end markers
                    // even when it loses every coded picture.
                    pending.get_or_insert(start..end).end = end;
                    if reader.push(nal, id)?.is_some() {
                        return Err(VvcCodecError::InvalidPicture {
                            reason: "unexpected projected AU boundary",
                        });
                    }
                }
                Reader::Layered(layered) => {
                    if let Some(au) = layered
                        .reader
                        .push_tracked(nal, id, |&source| *at = source)?
                    {
                        layered.commit(draft, &mut self.origins, au)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, draft: &mut IngestDraft) -> Option<Self> {
        match &mut self.reader {
            Reader::Independent { reader, pending } => {
                let group = pending.take()?;
                let mut at = SubUnitId((group.end - 1) as u32);
                let mut terminal = None;
                match reader.finish_tracked(
                    |&source| at = source,
                    Err,
                    |source| terminal = source.copied(),
                ) {
                    Ok(Some(au)) => commit_vvc_group(draft, au, group, &mut self.origins),
                    Ok(None) => return None,
                    Err(error) => {
                        unresolved(draft, terminal.unwrap_or(at), &error);
                        return None;
                    }
                }
            }
            Reader::Layered(layered) => {
                let mut at = layered
                    .pending
                    .back()
                    .map(|g| SubUnitId((g.end - 1) as u32))?;
                let result = match layered.reader.finish_tracked(|&source| at = source) {
                    Ok(Some(au)) => layered.commit(draft, &mut self.origins, au),
                    Ok(None) => return None,
                    Err(error) => Err(error),
                };
                if let Err(error) = result {
                    unresolved(draft, at, &error);
                    return None;
                }
            }
        }
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FrameId, codecs, targets};
    use tokio_util::bytes::Bytes;

    #[test]
    fn shared_vcl_record_cannot_overwrite_a_layered_reference_binding() {
        const DATA: &[u8] = include_bytes!("../../../../../codec/vvc/tests/vtm-ilrp.vvc");
        let source = ByteSource::from_bytes("ilrp.vvc", Bytes::from_static(DATA));
        let mut input = super::super::Stream::new(&source, codecs::VVC, "VVC", targets::ANNEX_B);
        let mut survey = VvcLayerSurvey::default();
        let mut splitter = VvcAccessUnitSplitter::default();
        // The first AU holds one base VCL (6) and one dependent VCL (11).
        for (i, (packet, payload)) in find_annexb_nalu_ranges(DATA).take(13).enumerate() {
            input.record(packet, payload.clone(), &mut ()).unwrap();
            let nal = VvcNalUnit::decode_exact(&DATA[payload]).unwrap();
            survey.observe(nal.header());
            assert!(splitter.push(nal, SubUnitId(i as u32)).unwrap().is_none());
        }
        let physical = splitter.finish().unwrap().unwrap();
        let VvcOlsSelection::Layered(plan) = survey.select_ols(&physical, None, None).unwrap()
        else {
            panic!()
        };
        let projected = plan.extract_au(physical).unwrap();
        let mut assembler = VvcLayeredAccessUnitAssembler::try_new(plan).unwrap();
        for (nal, tag) in projected {
            assert!(assembler.push(nal, *tag.original()).unwrap().is_none());
        }
        let au = assembler.finish().unwrap().unwrap();
        let units = &mut input.draft.sub_units;
        let mut index = AssemblyIndex::default();
        for invalid in [FrameId(5), FrameId(6)] {
            units[11].frame_id = invalid;
            assert!(index.attach_vvc_layered(units, 0..13, &au).is_none());
            assert!(index.frames().is_empty());
        }
        units[11].frame_id = FrameId(11);
        assert_eq!(index.attach_vvc_layered(units, 0..13, &au), Some(0..2));
        assert_eq!(index.frames()[0].record, FrameId(6));
        assert_eq!(index.frames()[1].record, FrameId(11));

        let mut tracker = VvcLayeredReferenceTracker::default();
        assert!(
            index
                .bind_vvc_layered_output(&mut tracker, 0..2, &au, &mut Default::default())
                .unwrap()
                .is_none()
        );
        let target = au.operating_point();
        let mut pictures = au.pictures();
        let lower = pictures.next().unwrap();
        let upper = pictures.next().unwrap();
        let frame = &index.frames()[1];
        assert!(frame.matches_vvc_picture_unit(units, &upper, target));
        assert!(!frame.matches_vvc_picture_unit(units, &lower, target));
        let other = crate::VvcOperatingPoint::try_new(0, 0).unwrap();
        assert!(!frame.matches_vvc_picture_unit(units, &upper, other));
        units[11].frame_id = FrameId(6);
        assert!(!frame.matches_vvc_picture_unit(units, &upper, target));
    }
}
