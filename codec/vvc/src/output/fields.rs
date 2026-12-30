//! H.274 §§3.47, 8.5.2, 8.6.2, 8.14.2, 8.15, 8.16.2, 8.17.2, 8.23.2, 8.25.2, 8.31.2, 8.32.2, 8.33.2, 8.34.2, 8.35.2 and 8.36.1.2.
//! Field pairs, display metadata and object identities share a CLVS.
use super::{
    OutputError, OutputResult, VvcAlphaOutput, VvcAlphaState, VvcDisplayOutput, VvcDisplayState,
    VvcFilmGrainOutput, VvcFilmGrainState, VvcFramePackingOutput, VvcOrderSignal, VvcOutputBatch,
    VvcSeiSource, face, masks, neural, omni, packed, phase, text,
};
use crate::{
    VvcLayerId,
    access::{TransformGroup, VvcColourTransformUpdate, VvcColourVolumeStatus},
};
use codec_h26x::{
    VvcAiUsageSummary, VvcConstituentFrame, VvcContentColourVolume, VvcDisplayOrientation,
    VvcFieldInfo, VvcFramePacking, VvcImageFormatSummary, VvcModalityInfo, VvcPackingId,
    VvcSampleAspectRatio, VvcSourcePictureTiming, VvcStereoViews,
};

#[derive(Clone, Copy, Debug)]
pub(super) enum Signal {
    Frame,
    Partial,
    Whole(usize, VvcFieldInfo),
}

impl Signal {
    pub(super) fn new(fields: bool, signal: Option<(usize, VvcFieldInfo)>) -> Self {
        match (fields, signal) {
            (false, _) => Self::Frame,
            (true, None) => Self::Partial,
            (true, Some((index, info))) => Self::Whole(index, info),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Previous<T> {
    // At a proven start, or immediately after a picture with no open pair.
    Closed,
    // No whole-picture FFI. Neither parity nor direction is provable.
    Partial,
    First { bottom: bool, id: T, nal: usize },
}

impl<T: Copy> Previous<T> {
    fn close(self) -> OutputResult<T, ()> {
        match self {
            Self::First { id, nal, .. } => Err(OutputError::Signal {
                id,
                signal: VvcOrderSignal::FieldPair(nal),
                reason: "field has no matching next field in output order",
            }),
            _ => Ok(()),
        }
    }

    fn release(self, id: T, signal: Signal) -> OutputResult<T, Self> {
        if let Signal::Whole(nal, info) = signal {
            let bottom = info.ffi_bottom_field_flag;
            match info.ffi_paired_with_next_field_flag {
                Some(false) => {
                    return match self {
                        Self::Partial => Ok(Self::Closed),
                        Self::First { bottom: first, .. } if first != bottom => Ok(Self::Closed),
                        _ => Err(OutputError::Signal {
                            id,
                            signal: VvcOrderSignal::FieldPair(nal),
                            reason: "field has no matching preceding field in output order",
                        }),
                    };
                }
                Some(true) => {
                    self.close()?;
                    return Ok(Self::First { bottom, id, nal });
                }
                None => {}
            }
        } else if matches!(signal, Signal::Partial) {
            return Ok(Self::Partial);
        }
        self.close()?;
        Ok(Self::Closed)
    }
}

/// A new declaration replaces the old one when the target is output,
/// even when the new value itself lasts for only one picture. A partial
/// update precludes a whole-picture claim until a complete replacement.
#[derive(Clone, Debug)]
pub(super) struct Persistent<T, S>(pub(super) Option<(VvcSeiSource<T>, S)>);

impl<T: Copy, S: Clone> Persistent<T, S> {
    pub(super) fn release(
        &mut self,
        id: T,
        local: Option<(usize, u32, S)>,
        persists: impl FnOnce(&S) -> bool,
    ) -> Option<(VvcSeiSource<T>, S)> {
        let Some((nal, rbsp_offset, state)) = local else {
            return self.0.clone();
        };
        let value = (
            VvcSeiSource {
                id,
                nal,
                rbsp_offset,
            },
            state,
        );
        self.0 = persists(&value.1).then(|| value.clone());
        Some(value)
    }
}

impl<T: Copy, S: Copy> Persistent<T, VvcDisplayState<S>> {
    fn release_scoped(
        &mut self,
        id: T,
        local: Option<(usize, u32, VvcDisplayState<S>)>,
        partial_persistent: bool,
        flag: impl FnOnce(S) -> bool,
    ) -> Option<(VvcSeiSource<T>, VvcDisplayState<S>)> {
        // A partial update can leave uncertainty on subsequent pictures
        // only when this or a preceding declaration could still apply.
        let uncertain = self.0.is_some() || partial_persistent;
        self.release(id, local, |state| match state {
            VvcDisplayState::Signalled(info) => flag(*info),
            VvcDisplayState::Cancelled => false,
            VvcDisplayState::Unknown => uncertain,
        })
    }

    fn display_scoped(
        &mut self,
        id: T,
        local: Option<(usize, u32, VvcDisplayState<S>)>,
        partial_persistent: bool,
        flag: impl FnOnce(S) -> bool,
        output: &mut Vec<VvcDisplayOutput<T, S>>,
    ) {
        if let Some((source, state)) = self.release_scoped(id, local, partial_persistent, flag) {
            output.push(VvcDisplayOutput { id, source, state });
        }
    }

    fn display(
        &mut self,
        id: T,
        local: Option<(usize, u32, VvcDisplayState<S>)>,
        flag: impl FnOnce(S) -> bool,
        output: &mut Vec<VvcDisplayOutput<T, S>>,
    ) {
        if let Some((source, state)) = self.release(id, local, |state| state.persists(flag)) {
            output.push(VvcDisplayOutput { id, source, state });
        }
    }
}

impl<T: Copy> Persistent<T, VvcDisplayState<codec_h26x::VvcEncoderOptimizationInfo>> {
    fn release_optimization(
        &mut self,
        id: T,
        target: crate::access::OptimizationInput,
        output: &mut Vec<super::VvcEncoderOptimizationOutput<T>>,
    ) -> OutputResult<T, ()> {
        let Some((source, state)) = self.release_scoped(
            id,
            target.local.map(VvcDisplayState::capture),
            target.partial_persistent,
            |info| info.eoi_persistence_flag,
        ) else {
            return Ok(());
        };
        if let VvcDisplayState::Signalled(info) = state {
            target.check(&info).map_err(|reason| OutputError::Signal {
                id: source.id,
                signal: VvcOrderSignal::EncoderOptimization(source.nal),
                reason,
            })?;
        }
        output.push(super::VvcEncoderOptimizationOutput {
            id,
            source,
            state,
            pic_quant: target.pic_quant,
            source_picture_indicated: target.source_picture_indicated,
        });
        Ok(())
    }
}

// H.274 §8.6.2. Output order within one CLVS defines temporal
// interleaving. Neither POC parity nor the carrier's TemporalId does.
#[derive(Clone, Copy, Debug)]
enum Constituent<T> {
    First(T, VvcPackingId, VvcStereoViews),
    Second,
}

#[derive(Clone, Debug)]
struct Packing<T> {
    active: Persistent<T, Option<VvcFramePacking>>,
    previous: Option<Constituent<T>>,
}

impl<T: Copy> Packing<T> {
    fn release(
        &mut self,
        id: T,
        signal: Signal,
        local: Option<(usize, u32, Option<VvcFramePacking>)>,
    ) -> Option<VvcFramePackingOutput<T>> {
        use VvcConstituentFrame::{Frame0, Frame1};
        let previous = self.previous.take();
        let (source, value) = self.active.release(id, local, |v| {
            // Partial coverage precludes a whole-picture claim until
            // replaced. A cancellation supersedes any application ID.
            v.is_none_or(|packing| {
                packing
                    .arrangement
                    .is_some_and(|p| p.fp_arrangement_persistence_flag)
            })
        })?;
        let mut event = VvcFramePackingOutput {
            id,
            source,
            state: match value {
                None => VvcDisplayState::Unknown,
                Some(v) if v.arrangement.is_none() => VvcDisplayState::Cancelled,
                Some(v) => VvcDisplayState::Signalled(v),
            },
            constituent: None,
            paired_with_previous: None,
        };
        if let Some(packing) = value
            && let Some(p) = packing.arrangement
            && let Some(origin) = p.temporal_frame()
            && matches!(signal, Signal::Frame)
        {
            // Only advance for complete frames. With fields, the FFI
            // pairing check is independent of temporal view identity.
            event.constituent = if local.is_some() {
                Some(origin)
            } else {
                previous.map(|prev| match prev {
                    Constituent::First(..) => Frame1,
                    Constituent::Second => Frame0,
                })
            };
            let app = packing.fp_arrangement_id;
            let views = p.fp_content_interpretation_type;
            self.previous = match event.constituent {
                Some(Frame0) => Some(Constituent::First(id, app, views)),
                Some(Frame1) => {
                    if let Some(Constituent::First(first, old_app, old_views)) = previous
                        && (app, views) == (old_app, old_views)
                    {
                        event.paired_with_previous = Some(first);
                    }
                    Some(Constituent::Second)
                }
                None => None,
            };
        }
        Some(event)
    }
}

/// H.274 §8.26.2. All updates from one picture supersede the previous
/// group together. A cancellation addresses the preceding group, not
/// other IDs signalled on the same picture. No composition is implied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VvcColourTransformsOutput<T> {
    pub id: T,
    /// Picture owning every source NAL, also for inherited declarations.
    pub declaration_id: T,
    group: TransformGroup,
}

impl<T> VvcColourTransformsOutput<T> {
    /// One source per ID in numeric order, not an application order.
    /// Only the persistent subset or uncertainty about previous coverage
    /// can survive beyond the declaring picture.
    pub fn updates(&self) -> impl ExactSizeIterator<Item = VvcColourTransformUpdate> + '_ {
        self.group.updates()
    }
}

#[derive(Clone, Debug)]
struct Clvs<T> {
    layer: VvcLayerId,
    ended: bool,
    queued: usize,
    previous: Previous<T>,
    packing: Packing<T>,
    omni: Option<Box<omni::History<T>>>,
    packed: Persistent<T, packed::Update>,
    transforms: Option<(T, TransformGroup)>,
    text: Option<text::History<T>>,
    neural: Option<Box<neural::History<T>>>,
    face: face::History<T>,
    grain: Persistent<T, VvcFilmGrainState>,
    volume: Persistent<T, VvcDisplayState<VvcContentColourVolume>>,
    source_timing: Persistent<T, VvcDisplayState<VvcSourcePictureTiming>>,
    modality: Persistent<T, VvcDisplayState<VvcModalityInfo>>,
    image_format: Persistent<T, VvcDisplayState<VvcImageFormatSummary>>,
    ai_usage: Persistent<T, VvcDisplayState<VvcAiUsageSummary>>,
    orientation: Persistent<T, VvcDisplayState<VvcDisplayOrientation>>,
    phase: Option<phase::History<T>>,
    optimization: Persistent<T, VvcDisplayState<codec_h26x::VvcEncoderOptimizationInfo>>,
    aspect_ratio: Persistent<T, VvcDisplayState<VvcSampleAspectRatio>>,
    alpha: Persistent<T, VvcAlphaState>,
    masks: Option<Box<masks::History<T>>>,
}

#[derive(Clone, Debug)]
pub(super) struct Queued {
    slot: usize,
    signal: Signal,
    packing: Option<(usize, u32, Option<VvcFramePacking>)>,
    omni: omni::Queued,
    packed: packed::Queued,
    transforms: Option<TransformGroup>,
    text: Option<crate::access::TextGroup>,
    face: face::Queued,
    grain: Option<(usize, u32, VvcFilmGrainState)>,
    volume_status: VvcColourVolumeStatus,
    volume: Option<(usize, u32, VvcDisplayState<VvcContentColourVolume>)>,
    source_timing: Option<(usize, u32, VvcDisplayState<VvcSourcePictureTiming>)>,
    source_timing_excluded: bool,
    modality: Option<(usize, u32, VvcDisplayState<VvcModalityInfo>)>,
    image_format: Option<(usize, u32, VvcDisplayState<VvcImageFormatSummary>)>,
    ai_usage: Option<(usize, u32, VvcDisplayState<VvcAiUsageSummary>)>,
    partial_modality_persistent: bool,
    partial_image_format_persistent: bool,
    partial_ai_usage_persistent: bool,
    orientation: Option<(usize, u32, VvcDisplayState<VvcDisplayOrientation>)>,
    phase: phase::Queued,
    optimization: Option<crate::access::OptimizationInput>,
    aspect_ratio: Option<(usize, u32, VvcDisplayState<VvcSampleAspectRatio>)>,
    alpha: Option<(usize, u32, VvcAlphaState)>,
    alpha_conflicts: u8,
    masks: masks::Queued,
}

/// At most one active slot per layer and one retired slot per pending
/// DPB picture. A layer-only CLVSS can leave older pictures queued.
#[derive(Clone, Debug)]
pub(super) struct Histories<T> {
    slots: Vec<Option<Clvs<T>>>,
    omni_ordinal: u64,
    packed: packed::Order<T>,
    phase_entries: usize,
    text: text::Budget,
    neural: neural::Budget,
    face: face::Budget,
    budget: masks::Budget,
}

impl<T> Default for Histories<T> {
    fn default() -> Self {
        Self {
            slots: Vec::new(),
            omni_ordinal: 0,
            packed: packed::Order::default(),
            phase_entries: 0,
            text: text::Budget::default(),
            neural: neural::Budget::default(),
            face: face::Budget::default(),
            budget: masks::Budget::default(),
        }
    }
}

impl<T: Copy> Histories<T> {
    fn active(&self, layer: VvcLayerId) -> Option<usize> {
        self.slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| s.layer == layer && !s.ended))
    }

    /// A picture selection may inspect reconstructed pixels before they
    /// are displayed. Replay just MI over this CLVS's pending POCs on a
    /// copy of its history. Never bump the DPB or publish provisional SEI.
    pub(super) fn preview_vui_colour<'a>(
        &self,
        current: (i32, T, &'a Queued),
        pending: impl Iterator<Item = (i32, T, &'a Queued)> + Clone,
        changes: &mut Vec<super::VvcVuiColourChange<T>>,
    ) {
        let (poc, _, queued) = current;
        let mut history = self.slots[queued.slot]
            .as_ref()
            .expect("queued CLVS")
            .modality
            .clone();
        let pending = pending.filter(|(_, _, q)| q.slot == queued.slot);
        if queued.modality.is_none()
            && history.0.is_none()
            && !pending
                .clone()
                .any(|(p, _, q)| p < poc && q.modality.is_some())
        {
            return;
        }
        // Only a local replacement can change an already queued picture.
        let mut order = pending
            .filter(|(p, _, _)| *p < poc || queued.modality.is_some())
            .chain(std::iter::once(current))
            .collect::<Vec<_>>();
        order.sort_unstable_by_key(|&(p, _, _)| p);
        for (p, id, q) in order {
            let ignore = history
                .release_scoped(id, q.modality, q.partial_modality_persistent, |info| {
                    info.mi_modality_info_persistence_flag
                })
                .is_some_and(|(_, state)| !state.permits_vui_colour());
            if p > poc || (p == poc && ignore) {
                changes.push(super::VvcVuiColourChange { id, ignore });
            }
        }
    }

    fn slot(&mut self, layer: VvcLayerId) -> usize {
        // Even an unannotated frame can follow a later-decoded update
        // in output order. Pin its slot now, before a layer-only restart.
        match self.active(layer) {
            Some(slot) => slot,
            None => {
                let i = self
                    .slots
                    .iter()
                    .position(Option::is_none)
                    .unwrap_or_else(|| {
                        self.slots.push(None);
                        self.slots.len() - 1
                    });
                self.slots[i] = Some(Clvs {
                    layer,
                    ended: false,
                    queued: 0,
                    previous: Previous::Closed,
                    omni: None,
                    packed: Persistent(None),
                    transforms: None,
                    text: None,
                    neural: None,
                    face: face::History::default(),
                    packing: Packing {
                        active: Persistent(None),
                        previous: None,
                    },
                    grain: Persistent(None),
                    volume: Persistent(None),
                    source_timing: Persistent(None),
                    modality: Persistent(None),
                    image_format: Persistent(None),
                    ai_usage: Persistent(None),
                    orientation: Persistent(None),
                    phase: None,
                    optimization: Persistent(None),
                    aspect_ratio: Persistent(None),
                    alpha: Persistent(None),
                    masks: None,
                });
                i
            }
        }
    }

    /// A hidden picture can start a base or supersede an update by POC,
    /// even though it never triggers its own DPB output.
    pub(super) fn hidden_neural(
        &mut self,
        layer: VvcLayerId,
        input: crate::access::OutputSignals<'_>,
        id: T,
        poc: i32,
    ) -> OutputResult<T, ()> {
        let slot = self.slot(layer);
        let clvs = self.slots[slot].as_mut().expect("active CLVS");
        self.neural.queue(&mut clvs.neural, input, id, poc, false)?;
        Ok(())
    }

    pub(super) fn queue(
        &mut self,
        layer: VvcLayerId,
        signal: Signal,
        input: crate::access::OutputSignals<'_>,
        id: T,
        poc: i32,
    ) -> OutputResult<T, Queued> {
        self.text.queue(input.text)?;
        let slot = self.slot(layer);
        let clvs = self.slots[slot].as_mut().expect("active CLVS");
        self.neural.queue(&mut clvs.neural, input, id, poc, true)?;
        let face = self.face.queue(&mut clvs.face, input)?;
        clvs.queued += 1;
        Ok(Queued {
            slot,
            signal,
            packing: input.packing,
            text: input.text.cloned(),
            face,
            omni: omni::Queued::capture(input.omni, &mut self.omni_ordinal),
            packed: packed::Queued::capture(layer, input),
            transforms: input.transforms.cloned(),
            grain: VvcFilmGrainState::capture(input),
            volume_status: input.volume_status,
            volume: input.volume.map(VvcDisplayState::capture),
            source_timing: input.source_timing.map(VvcDisplayState::capture),
            source_timing_excluded: input.source_timing_excluded,
            modality: input.modality.map(VvcDisplayState::capture),
            image_format: input.image_format.map(VvcDisplayState::capture),
            ai_usage: input.ai_usage.map(VvcDisplayState::capture),
            partial_modality_persistent: input.partial_modality_persistent,
            partial_image_format_persistent: input.partial_image_format_persistent,
            partial_ai_usage_persistent: input.partial_ai_usage_persistent,
            orientation: input.orientation.map(VvcDisplayState::capture),
            phase: phase::Queued::capture(input),
            optimization: input.optimization,
            aspect_ratio: input.aspect_ratio.map(VvcDisplayState::capture),
            alpha: VvcAlphaState::capture(input),
            alpha_conflicts: input.alpha_conflicts,
            masks: masks::Queued::capture(input.masks, layer, &mut self.budget),
        })
    }

    pub(super) fn release(
        &mut self,
        id: T,
        poc: i32,
        Queued {
            slot,
            signal,
            packing,
            omni,
            packed,
            transforms,
            text,
            face,
            grain,
            volume_status,
            volume,
            source_timing,
            source_timing_excluded,
            modality,
            ai_usage,
            image_format,
            partial_modality_persistent,
            partial_ai_usage_persistent,
            partial_image_format_persistent,
            orientation,
            phase,
            optimization,
            aspect_ratio,
            alpha,
            alpha_conflicts,
            masks,
        }: Queued,
        group: Option<&packed::Group<T>>,
        batch: &mut VvcOutputBatch<T>,
    ) -> OutputResult<T, ()> {
        let clvs = self.slots[slot].as_mut().expect("queued CLVS");
        clvs.previous = clvs.previous.release(id, signal)?;
        self.neural
            .release(&mut clvs.neural, id, poc, &mut batch.neural_filters)?;
        self.face
            .release(&mut clvs.face, id, face, &mut batch.face_video)?;
        packed.release(
            id,
            group,
            &mut self.packed,
            &mut clvs.packed,
            &mut batch.packed_regions,
        )?;
        masks.release(
            id,
            &mut clvs.masks,
            &mut self.budget,
            &mut batch.object_masks,
        )?;
        if let Some((source, state)) = clvs.grain.release(id, grain, |v| v.persists()) {
            batch
                .film_grain
                .push(VvcFilmGrainOutput { id, source, state });
        }
        self.text
            .release(id, text, &mut clvs.text, &mut batch.text_descriptions)?;
        let group = if let Some(local) = transforms {
            clvs.transforms = local.persisted(clvs.transforms.is_some()).map(|g| (id, g));
            Some((id, local))
        } else {
            clvs.transforms.clone()
        };
        if let Some((declaration_id, group)) = group {
            batch.colour_transforms.push(VvcColourTransformsOutput {
                id,
                declaration_id,
                group,
            });
        }
        if let Some((source, state)) = clvs.alpha.release(id, alpha, |v| v.persists()) {
            if let VvcAlphaState::Signalled(info) = state
                && alpha_conflicts & (1 << info.alpha_channel_bit_depth_minus8) != 0
            {
                return Err(OutputError::Signal {
                    id: source.id,
                    signal: VvcOrderSignal::AlphaChannel(source.nal),
                    reason: "persistent ACI bit depth differs from an associated picture",
                });
            }
            batch
                .alpha_channel
                .push(VvcAlphaOutput { id, source, state });
        }

        clvs.ai_usage.display_scoped(
            id,
            ai_usage,
            partial_ai_usage_persistent,
            |info| info.persistent,
            &mut batch.ai_usage_restrictions,
        );
        clvs.image_format.display_scoped(
            id,
            image_format,
            partial_image_format_persistent,
            |info| info.persistent,
            &mut batch.image_format_metadata,
        );

        let volume_status = if let Some((source, state)) =
            clvs.modality
                .release_scoped(id, modality, partial_modality_persistent, |info| {
                    info.mi_modality_info_persistence_flag
                }) {
            batch.modality.push(VvcDisplayOutput { id, source, state });
            state.colour_volume_status(volume_status)
        } else {
            volume_status
        };
        // The preferred transfer can change eligibility in decoding
        // order. Freeze it with each picture, including delayed output.
        match volume_status {
            VvcColourVolumeStatus::Applicable => clvs.volume.display(
                id,
                volume,
                |v| v.ccv_persistence_flag,
                &mut batch.content_colour_volume,
            ),
            VvcColourVolumeStatus::Ignored => {}
            VvcColourVolumeStatus::Unknown => {
                // Do not let an uncertain replacement resurrect a stale
                // declaration when whole-picture evidence resumes.
                // With no prior state, neither a cancellation nor a
                // one-picture declaration can affect the next picture.
                if let Some((nal, offset, state)) = volume
                    && (clvs.volume.0.is_some() || state.persists(|v| v.ccv_persistence_flag))
                {
                    clvs.volume
                        .release(id, Some((nal, offset, VvcDisplayState::Unknown)), |_| true);
                }
            }
        }
        let packing = clvs.packing.release(id, signal, packing);
        batch.frame_packing.extend(packing);
        omni.release(id, packing, &mut clvs.omni, &mut batch.omnidirectional)?;
        // An FFI duplicate is still output. Apply the update at this
        // point but withhold the interval only for this picture.
        if let Some((source, state)) = clvs.source_timing.release(id, source_timing, |state| {
            state.persists(|info| info.spti_persistence_flag)
        }) {
            let state = if source_timing_excluded && matches!(state, VvcDisplayState::Signalled(_))
            {
                VvcDisplayState::Unknown
            } else {
                state
            };
            batch
                .source_picture_timing
                .push(VvcDisplayOutput { id, source, state });
        }
        phase.release(
            id,
            &mut clvs.phase,
            &mut self.phase_entries,
            &mut batch.phase_indication,
        )?;
        if let Some(target) = optimization {
            clvs.optimization
                .release_optimization(id, target, &mut batch.encoder_optimization)?;
        }

        clvs.orientation.display(
            id,
            orientation,
            |s| s.display_orientation_persistence_flag,
            &mut batch.display_orientation,
        );
        clvs.aspect_ratio.display(
            id,
            aspect_ratio,
            |s| s.sari_persistence_flag,
            &mut batch.sample_aspect_ratio,
        );
        clvs.queued -= 1;
        if clvs.ended && clvs.queued == 0 {
            self.close(slot)?;
        }
        Ok(())
    }

    pub(super) fn end_layer(&mut self, layer: VvcLayerId) -> OutputResult<T, ()> {
        if let Some(slot) = self.active(layer) {
            let clvs = self.slots[slot].as_mut().expect("active CLVS");
            clvs.ended = true;
            if clvs.queued == 0 {
                self.close(slot)?;
            }
        }
        Ok(())
    }

    fn close(&mut self, slot: usize) -> OutputResult<T, ()> {
        let clvs = self.slots[slot].take().expect("active or queued CLVS");
        clvs.previous.close()?;
        self.text.retire(clvs.text);
        self.neural.retire(clvs.neural);
        self.face.retire(clvs.face);
        if let Some(history) = clvs.phase {
            self.phase_entries -= history.len();
        }
        if let Some(history) = clvs.masks {
            history.retire(&mut self.budget);
        }
        Ok(())
    }

    pub(super) fn finish(&mut self, discard: bool) -> OutputResult<T, ()> {
        if !discard {
            for clvs in self.slots.iter().flatten() {
                debug_assert_eq!(clvs.queued, 0);
                clvs.previous.close()?;
            }
        }
        self.slots.clear();
        self.packed = packed::Order::default();
        self.phase_entries = 0;
        self.text = text::Budget::default();
        self.neural = neural::Budget::default();
        self.face = face::Budget::default();
        self.budget = masks::Budget::default();
        Ok(())
    }
}
