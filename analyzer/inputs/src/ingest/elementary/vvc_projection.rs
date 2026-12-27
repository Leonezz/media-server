//! Physical Annex B indexing stays independent of the §C.6 stream selected
//! for playback. Only OLS decisions and original SubUnitIds enter the index.
use super::{
    AnalyzerResult, ByteSource, IndexObserver, IndexPhase, IngestDraft, Range, SubUnitId,
    VvcAccessUnitAssembler, VvcAnnexB, VvcConfig, VvcNalUnit, VvcOrigin, VvcOrigins, VvcParameter,
    commit_vvc_group, find_annexb_nalu_ranges, missing_vvc_zero, unresolved,
};
use codec_vvc::{
    VvcCodecError, VvcCodecResult, VvcNaluHeader, VvcNaluType,
    access::{
        VvcAccessUnitSplitter, VvcExtractionSource, VvcIndependentSubBitstream, VvcLayerSurvey,
        VvcNalRewrite, VvcPhysicalAccessUnit,
    },
};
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

type Group = Vec<(VvcNalUnit, SubUnitId)>;

pub(super) struct Projection<'a> {
    source: &'a ByteSource,
    survey: VvcLayerSurvey,
    requested: Option<crate::VvcOperatingPoint>,
    splitter: VvcAccessUnitSplitter<SubUnitId>,
    selected: Option<Selected>,
    // Only coordinates are retained. A later CVS can select a layer that
    // first announced its parameter sets while another OLS was in use.
    history: std::collections::BTreeMap<(VvcParameter, u8), SubUnitId>,
}

impl<'a> Projection<'a> {
    /// §C.6 step 9 refers to all VCL layers, including those absent from
    /// this AU. The common implicit-VPS path stops at the very first VCL.
    pub(super) fn probe(
        source: &'a ByteSource,
        observer: &mut dyn IndexObserver,
        requested: Option<crate::VvcOperatingPoint>,
    ) -> AnalyzerResult<Option<Self>> {
        let data = source.as_slice();
        let mut survey = VvcLayerSurvey::default();
        let mut has_vps = false;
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
            if header.must_discard() {
                continue;
            }
            has_vps |= header.nal_unit_type == VvcNaluType::VpsNut;
            if requested.is_none() && header.nal_unit_type.is_vcl() && !has_vps {
                return Ok(None);
            }
            survey.observe(header);
        }
        Ok(
            (requested.is_some() || survey.is_multilayer()).then(|| Self {
                source,
                survey,
                requested,
                splitter: VvcAccessUnitSplitter::default(),
                selected: None,
                history: Default::default(),
            }),
        )
    }

    pub(super) fn record(&mut self, draft: &mut IngestDraft) -> AnalyzerResult<()> {
        let frame = draft.frames.last().expect("indexed NAL record");
        if frame.is_corrupted || frame.sub_units.is_empty() {
            self.close(draft);
            return Ok(());
        }
        let id = frame.sub_units[0];
        let bytes = self.source.slice_bytes(frame.payload_range.clone())?;
        match VvcNalUnit::decode_exact(bytes).and_then(|nal| self.splitter.push(nal, id)) {
            Ok(Some(group)) => self.process(draft, group)?,
            Ok(None) => (),
            Err(error) => {
                self.close(draft);
                unresolved(draft, id, &error);
            }
        }
        Ok(())
    }

    fn process(
        &mut self,
        draft: &mut IngestDraft,
        physical: VvcPhysicalAccessUnit<SubUnitId>,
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
            self.close_selected(draft);
            self.history.clear();
            return Ok(());
        }
        let id = group
            .iter()
            .find(|(n, _)| n.header().nal_unit_type.is_vcl())
            .map_or(group[0].1, |(_, id)| *id);
        if physical.starts_cvs() || self.selected.is_none() {
            let previous = self.selected.as_ref().map(|s| s.plan.operating_point());
            let plan = self.survey.select(&physical, self.requested, previous);
            let plan = if self.requested.is_some() {
                plan.diagnose(crate::AnalyzerError::RecordingSample)?
            } else {
                match plan {
                    Ok(plan) => plan,
                    Err(error) => {
                        self.close_selected(draft);
                        unresolved(draft, id, &error);
                        return Ok(());
                    }
                }
            };
            if self.selected.as_ref().is_some_and(|s| {
                s.plan.layer_id() != plan.layer_id()
                    || s.plan.operating_point() != plan.operating_point()
            }) {
                // Layer-local POC, DPB and decoder histories never cross an
                // OLS switch. Parameter slots are restored separately.
                self.close_selected(draft);
            }
            if let Some(selected) = self.selected.as_mut() {
                selected.plan = plan;
            } else {
                self.selected = Some(self.restore(draft, plan)?);
            }
        }
        for (nal, tag) in group {
            if !nal.must_discard()
                && let Some(key) = VvcParameter::key(nal)
            {
                self.history.insert((key, nal.header().temporal_id()), *tag);
            }
        }
        if let Err(error) = self
            .selected
            .as_mut()
            .expect("selected OLS")
            .push(draft, physical.into_units())
        {
            self.close_selected(draft);
            self.history.clear();
            unresolved(draft, id, &error);
        }
        Ok(())
    }

    fn close(&mut self, draft: &mut IngestDraft) {
        self.close_selected(draft);
        self.history.clear();
        self.splitter = VvcAccessUnitSplitter::default();
    }

    fn restore(
        &self,
        draft: &IngestDraft,
        plan: VvcIndependentSubBitstream,
    ) -> AnalyzerResult<Selected> {
        use std::collections::BTreeMap;
        let mut selected = Selected::new(plan);
        let mut slots = BTreeMap::new();
        for ((key, tid), &id) in &self.history {
            if *tid > selected.plan.operating_point().highest_tid() {
                continue;
            }
            // §C.6 removes higher temporal sublayers first. A later removed
            // version of the same slot cannot mask an earlier kept one.
            let unit = &draft.sub_units[id.0 as usize];
            let data = &self.source.as_slice()[unit.byte_range.clone()];
            let header =
                VvcNaluHeader::from_prefix(data).diagnose(crate::AnalyzerError::RecordingSample)?;
            if header.nal_unit_type == VvcNaluType::VpsNut
                || header.nuh_layer_id == selected.plan.layer_id()
            {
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
            selected
                .origins
                .positions
                .insert(key.clone(), VvcOrigin::Unit(id));
        }
        if !nals.is_empty() {
            selected.reader = VvcAccessUnitAssembler::try_with_parameter_sets(&nals)
                .diagnose(crate::AnalyzerError::RecordingSample)?
                .with_operating_point(selected.plan.operating_point());
        }
        Ok(selected)
    }

    fn close_selected(&mut self, draft: &mut IngestDraft) {
        if let Some(mut selected) = self.selected.take() {
            selected.finish(draft);
        }
    }

    pub(super) fn finish(mut self, draft: &mut IngestDraft) -> AnalyzerResult<()> {
        match self.splitter.finish() {
            Ok(Some(group)) => self.process(draft, group)?,
            Ok(None) => (),
            Err(error) => {
                if let Some(id) = draft.sub_units.last().map(|u| u.id) {
                    unresolved(draft, id, &error);
                }
            }
        }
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
    plan: VvcIndependentSubBitstream,
    reader: VvcAccessUnitAssembler<SubUnitId>,
    origins: VvcOrigins,
    pending: Option<Range<usize>>,
}

impl Selected {
    fn new(plan: VvcIndependentSubBitstream) -> Self {
        Self {
            reader: VvcAccessUnitAssembler::default().with_operating_point(plan.operating_point()),
            plan,
            origins: VvcOrigins::default(),
            pending: None,
        }
    }

    fn push(&mut self, draft: &mut IngestDraft, group: Group) -> VvcCodecResult<()> {
        let start = group[0].1.0 as usize;
        let end = group[group.len() - 1].1.0 as usize + 1;
        let units = self.plan.extract_au(group)?;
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
        for (nal, source) in units {
            let id = *source.original();
            if matches!(source, VvcExtractionSource::Rewritten(_)) {
                draft
                    .container_configs
                    .video_assembly
                    .vvc_projection
                    .insert(id, VvcProjection::Rewritten(self.plan.rewrite()));
            }
            if let Some(au) = self.reader.finish_before(&nal)? {
                let previous = self.pending.take().expect("projected AU origin");
                commit_vvc_group(draft, au, previous, &mut self.origins);
            }
            // A source AU can lose all pictures and still contribute PPS,
            // APS or end markers. Only the selected assembler may commit.
            self.pending.get_or_insert(start..end).end = end;
            if self.reader.push(nal, id)?.is_some() {
                return Err(VvcCodecError::InvalidPicture {
                    reason: "unexpected projected AU boundary",
                });
            }
        }
        Ok(())
    }

    fn finish(&mut self, draft: &mut IngestDraft) {
        let Some(group) = self.pending.take() else {
            return;
        };
        match self.reader.finish() {
            Ok(Some(au)) => commit_vvc_group(draft, au, group, &mut self.origins),
            Ok(None) => (),
            Err(error) => unresolved(draft, SubUnitId((group.end - 1) as u32), &error),
        }
    }
}
