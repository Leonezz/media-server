//! A layered AU is one reconstruction transaction even though Annex B
//! indexes each PU on a distinct physical record. Consume pending results
//! in that order, never by POC alone.
use std::collections::{BTreeMap, VecDeque};

use super::{FrameId, FrameSyntax, Record, SubUnitId, VideoIssue, VvcNalUnit, vvc};
use codec_h26x::VideoSignal;
use codec_vvc::{
    VvcApsType, VvcNaluType, VvcSyntax,
    access::{VvcLayeredAccessUnit, VvcLayeredAccessUnitAssembler, VvcOlsPlan},
};

struct Binding {
    record: FrameId,
    first: SubUnitId,
    signal: Option<VideoSignal>,
}

pub(super) struct Layered {
    anchor: FrameId,
    // Only suffixes delivered by complete, successfully decoded AUs.
    suffixes: BTreeMap<(VvcApsType, u8), SubUnitId>,
    reader: Option<VvcLayeredAccessUnitAssembler<SubUnitId>>,
    decoder: vvc::LayeredDecoder,
    pending: VecDeque<(Binding, Option<vvc::Picture>)>,
}

impl Layered {
    pub(super) fn new(anchor: FrameId) -> Self {
        Self {
            anchor,
            suffixes: BTreeMap::new(),
            reader: None,
            decoder: vvc::LayeredDecoder::with_block_maps(super::MAX_BLOCK_BYTES),
            pending: VecDeque::new(),
        }
    }

    fn assemble(
        &mut self,
        input: &Record<'_>,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<VvcLayeredAccessUnit<SubUnitId>, VideoIssue> {
        let frame = input.assembly;
        let FrameSyntax::Vvc {
            operating_point, ..
        } = frame.syntax
        else {
            return Err("Expected a layered VVC access unit".into());
        };
        // The replay may have started at an earlier suffix producer. At
        // each CVSS restore its own VPS, selection and surviving slots.
        let mut initial = Vec::new();
        let restart = input.index.vvc_layered_restart(frame.record);
        if let Some((selected, survey)) = restart {
            let sets = input.vvc_restart_sets(stop)?;
            input.vvc_group(stop, |id, nal| {
                initial.push((id, nal));
                Ok(())
            })?;
            let vps = if (selected.0 as usize) < frame.group.start {
                sets.iter()
                    .find(|(id, _)| *id == Some(selected))
                    .map(|(_, n)| n)
            } else {
                initial
                    .iter()
                    .take_while(|(_, n)| !n.header().nal_unit_type.is_vcl())
                    .find(|(id, _)| *id == selected)
                    .map(|(_, n)| n)
            }
            .ok_or("Missing selected VVC VPS at the replay anchor")?;
            let plan = VvcOlsPlan::restore(vps, operating_point, survey)
                .map_err(vvc::DecodeError::from)?;
            self.reader = Some(
                VvcLayeredAccessUnitAssembler::try_with_parameter_sets(
                    plan,
                    sets.iter().map(|(_, n)| n),
                )
                .map_err(vvc::DecodeError::from)?,
            );
            // Re-reading a parameter snapshot does not prove delivery.
            // Even identical bytes at a different source must not survive.
            self.suffixes
                .retain(|_, source| sets.iter().any(|(id, _)| *id == Some(*source)));
            self.decoder
                .reselect(|kind, id| self.suffixes.contains_key(&(kind, id)));
        }
        let reader = self.reader.as_mut().ok_or("Missing layered VVC restart")?;
        let mut complete = None;
        let mut feed = |id: SubUnitId, nal: VvcNalUnit| -> Result<(), VideoIssue> {
            if complete.is_some() {
                return Err("Unexpected VVC NAL after a committed layered AU".into());
            }
            // EOB commits the final group on push. Without EOB the actual
            // indexed boundary below commits it while preserving the CVS.
            complete = reader.push(nal, id).map_err(vvc::DecodeError::from)?;
            Ok(())
        };
        if restart.is_some() {
            for (id, nal) in initial {
                if stop() {
                    return Err(VideoIssue::Cancelled);
                }
                feed(id, nal)?;
            }
        } else {
            input.vvc_group(stop, feed)?;
        }
        let au = match complete {
            Some(au) => au,
            None => reader
                .finish_access_unit()
                .map_err(vvc::DecodeError::from)?
                .ok_or("Incomplete layered VVC access unit")?,
        };
        if au.operating_point() != operating_point || au.starts_cvs() != restart.is_some() {
            return Err("Replayed VVC operating point or CVS changed".into());
        }
        Ok(au)
    }

    // Verify every PU against the immutable index before reconstructing
    // any of them. POC is unique only within a layer.
    fn bind(
        &self,
        input: &Record<'_>,
        au: &VvcLayeredAccessUnit<SubUnitId>,
        anchor: FrameId,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<Vec<Binding>, VideoIssue> {
        let first = SubUnitId(input.assembly.coded.start as u32);
        let mut frames = input.index.for_unit(first);
        let mut group = Vec::with_capacity(au.pictures().len());
        for pu in au.pictures() {
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            let frame = frames.next().ok_or("Missing indexed VVC picture unit")?;
            if frame.group != input.assembly.group
                || !frame.matches_vvc_picture_unit(
                    &input.session.sub_units,
                    &pu,
                    au.operating_point(),
                )
                || input
                    .session
                    .frame(frame.record)
                    .is_none_or(|r| r.is_corrupted || r.is_error_propagated)
                || input
                    .session
                    .reference_lists(frame.record)
                    .and_then(|l| l.replay_start(input.session, frame.record))
                    != Some(anchor)
            {
                return Err("VVC replay disagrees with the indexed picture unit".into());
            }
            group.push(Binding {
                record: frame.record,
                first: SubUnitId(frame.coded.start as u32),
                signal: pu.config().sequence().vui.as_ref().and_then(|v| v.signal()),
            });
        }
        if frames.next().is_some()
            || group
                .first()
                .is_none_or(|b| b.record != input.assembly.record)
        {
            return Err("VVC replay did not start on the first picture unit".into());
        }
        Ok(group)
    }

    pub(super) fn push(
        &mut self,
        input: &Record<'_>,
        anchor: FrameId,
        target: FrameId,
        verify: bool,
        stop: &mut dyn FnMut() -> bool,
    ) -> Result<(Option<vvc::Picture>, Option<VideoSignal>), VideoIssue> {
        if anchor < self.anchor || anchor > input.assembly.record {
            return Err("Incomplete layered VVC replay history".into());
        }
        let first = SubUnitId(input.assembly.coded.start as u32);
        if self.pending.is_empty() {
            let au = self.assemble(input, stop)?;
            let group = self.bind(input, &au, anchor, stop)?;
            // Preserve evidence for a subsequent seek into this same
            // AU even when its first PU was requested as a thumbnail.
            let observe = group
                .iter()
                .enumerate()
                .any(|(i, b)| b.record == target && (verify || i + 1 < group.len()));
            let pictures = if observe {
                self.decoder.decode(&au)
            } else {
                self.decoder.decode_without_block_maps(&au)
            }
            .map_err(|error| {
                let issue = VideoIssue::from(error.source);
                match error.picture_index.and_then(|i| group.get(i)) {
                    Some(binding) => issue.in_record(binding.record),
                    None => issue,
                }
            })?;
            if stop() {
                return Err(VideoIssue::Cancelled);
            }
            if pictures.len() != group.len() {
                return Err("Incomplete layered VVC reconstruction".into());
            }
            for (nal, source) in au.units() {
                if let VvcSyntax::Aps(aps) = nal.syntax() {
                    let slot = (aps.aps_params_type, aps.aps_adaptation_parameter_set_id);
                    if nal.header().nal_unit_type == VvcNaluType::SuffixApsNut {
                        self.suffixes.insert(slot, *source);
                    } else {
                        self.suffixes.remove(&slot);
                    }
                }
            }
            self.pending.extend(group.into_iter().zip(pictures));
        }
        let (binding, picture) = self
            .pending
            .pop_front()
            .filter(|(b, _)| b.record == input.assembly.record && b.first == first)
            .ok_or("Missing pending VVC picture unit")?;
        Ok((picture, binding.signal))
    }
}
