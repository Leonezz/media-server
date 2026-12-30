//! Translate a single initialization's resolved AV2 associations into
//! session track identities. Never join by tkhd ID across initializations.

use std::{collections::HashMap, sync::Arc};

use analyzer_core::model::PreviewLimit;
use analyzer_core::presentation::DisplayEventId;
use codec_av2::{
    assembly::{Av2DecodeStep, Av2Output, Av2TemporalUnit},
    frame::Av2FrameSources,
};
use mp4_adapter::demux::Av2DirectBinding;
use mp4_adapter::inventory::Mp4TrackInventory;
use mp4_adapter::track::{Av2EmbeddedAlphaPair, Av2PairLayout, Av2PairTimeline, Av2PlaneTime};
use mp4_formats::{
    boxes::{Av2AlphaIssue, Av2AlphaRole, moov::TrackInventory},
    fourcc::FourCC,
};

use super::{
    Mp4DescriptionStatus, Mp4VideoEdit, Mp4VideoProjection, description::Local, inventory::issue,
};
use crate::{
    AnalyzerResult, FrameId, FrameKind, IndexObserver, IndexPhase, MediaTrack, PacketId, SubUnitId,
    TrackCapabilityReason, TrackId, codecs,
    ingest::{IngestDraft, elementary::FrameSyntax},
};

/// What an occurrence supplies under the sample's embedded-layer declarations.
/// Separate auxiliary tracks have their own timeline and association.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mp4Av2Plane {
    Independent,
    Colour { opacity: DisplayEventId },
    MissingOrAmbiguousOpacity,
    Auxiliary(analyzer_core::presentation::AuxiliaryPlane),
}

/// Absence from the map means no alpha association. An invalid declaration
/// must never cause a mask to be selected as an independent picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EmbeddedAssociation {
    Resolved(Mp4Av2EmbeddedAlpha),
    Invalid,
}

impl EmbeddedAssociation {
    pub(crate) fn binding(&self) -> Option<&Mp4Av2EmbeddedAlpha> {
        match self {
            Self::Resolved(v) => Some(v),
            Self::Invalid => None,
        }
    }
}

/// AV2-ISOBMFF §§3.2 and 3.5.1.2. Multiple pictures can share the
/// sample's clock. Keep the actual instructions, including an SEF that
/// supplies its own composition time. A hidden picture supplies no plane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Av2EmbeddedAlpha {
    pub pairs: Arc<[Av2EmbeddedAlphaPair]>,
    pub colour: Box<[SubUnitId]>,
    pub opacity: Box<[SubUnitId]>,
    pub(super) aligned_raster: bool,
    // Other views can carry a presentation time even in a sparse sample
    // with no colour or opacity for this particular pair.
    pub(crate) has_other_output: bool,
}

impl Mp4Av2EmbeddedAlpha {
    pub(super) fn bind(
        pairs: Arc<[Av2EmbeddedAlphaPair]>,
        unit: &Av2TemporalUnit,
        units: &[SubUnitId],
        aligned_raster: bool,
    ) -> Self {
        let texture = pairs[0].texture;
        let mut colour = Vec::new();
        let mut opacity = Vec::new();
        let mut has_other_output = false;
        for frame in unit
            .frames()
            .iter()
            .filter(|f| f.output() != Av2Output::NotOutput)
        {
            // Units::Sample indexed one physical unit per assembled OBU.
            let id = units[frame.obu_range().start];
            if texture.matches(frame) {
                colour.push(id);
            } else if pairs.iter().any(|pair| pair.alpha.matches(frame)) {
                opacity.push(id);
            } else {
                has_other_output = true;
            }
        }
        Self {
            pairs,
            colour: colour.into(),
            opacity: opacity.into(),
            has_other_output,
            aligned_raster,
        }
    }
}

/// A colour track can be linked to at most one AV2 alpha track. An alpha
/// track may serve several colour tracks. Validity covers the declaration,
/// not timing, frame correspondence or support for joint decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Av2Alpha {
    pub role: Av2AlphaRole,
    pub related_tracks: Arc<[TrackId]>,
    pub valid: bool,
    // A slot or decoder reset cannot change the plane of this link.
    // None means that exact pixel correspondence is no longer established.
    pub(super) direct: Option<Av2DirectBinding>,
    pub(crate) layout: Option<Av2PairLayout>,
    // Export always visits both tracks in decode order.
    samples: Arc<[(FrameId, FrameId)]>,
    // Allocate only for a reordering or samples discarded on open entry.
    presented: Option<Arc<[Option<FrameId>]>>,
    // Only mismatches need storage. The key is the colour picture's ID;
    // a reordered mask may have been decoded at a different instant.
    visual_issues: Arc<HashMap<FrameId, (FrameId, FourCC)>>,
    // Half-open ranges of colour samples that cannot end a complete clip.
    // The right endpoint is the first subsequent complete pair prefix.
    pending_ranges: Arc<[(FrameId, FrameId)]>,
}

impl Mp4Av2Alpha {
    pub(super) fn clip_end(&self, colour: FrameId) -> FrameId {
        let i = self
            .pending_ranges
            .partition_point(|&(_, end)| end <= colour);
        match self.pending_ranges.get(i) {
            Some(&(start, end)) if colour >= start => end,
            _ => colour,
        }
    }

    /// The auxiliary record matching a colour sample in composition order.
    /// This retains decoder preroll even when excluded from the movie edit.
    pub fn auxiliary_sample(&self, colour: FrameId) -> Option<FrameId> {
        let i = self.samples.binary_search_by_key(&colour, |p| p.0).ok()?;
        self.presented
            .as_ref()
            .map_or(Some(self.samples[i].1), |ids| ids[i])
    }

    /// The physical sample and grouping type that prevent an aligned alpha preview.
    pub fn visual_issue(&self, colour: FrameId) -> Option<(FrameId, FourCC)> {
        self.visual_issues.get(&colour).copied()
    }

    pub(crate) fn coded_auxiliary(&self, colour: FrameId) -> Option<FrameId> {
        let i = self.samples.binary_search_by_key(&colour, |p| p.0).ok()?;
        Some(self.samples[i].1)
    }

    pub(crate) fn paired(&self) -> bool {
        !self.samples.is_empty()
    }

    pub(crate) fn samples(&self) -> &[(FrameId, FrameId)] {
        &self.samples
    }
}

pub(super) fn reason(role: Av2AlphaRole, valid: bool) -> TrackCapabilityReason {
    let summary = match (role, valid) {
        (_, false) => "Invalid or unresolved AV2 alpha association",
        (Av2AlphaRole::Colour, true) => "Preview requires the linked AV2 alpha track",
        (Av2AlphaRole::Auxiliary, true) => "AV2 alpha is only presented with its colour track",
    };
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        crate::Key::literal("mp4_av2_alpha"),
        summary,
    ))
}

pub(super) fn auxiliary_reason() -> TrackCapabilityReason {
    TrackCapabilityReason::PreviewLimit(PreviewLimit::new(
        crate::Key::literal("mp4_auxiliary_video"),
        "Auxiliary video is not independently presented",
    ))
}

pub(super) fn restrict(track: &mut MediaTrack, association: Option<&Mp4Av2Alpha>) {
    let Some(info) = &mut track.container_info else {
        return;
    };
    if association.is_none()
        && info.handler_fourcc.as_bytes() != mp4_formats::fourcc::FourCC::AUXV.as_bytes()
    {
        return;
    }
    let caps = &mut info.capabilities;
    caps.demux_supported = false;
    caps.preview_compatible = false;
    match &caps.reason {
        Some(
            TrackCapabilityReason::UnsupportedEssentialGroup { .. }
            | TrackCapabilityReason::Encrypted { .. }
            | TrackCapabilityReason::InvalidDecoderConfig { .. },
        ) => {}
        Some(TrackCapabilityReason::PreviewLimit(limit))
            if limit.kind() == crate::Key::literal("mp4_av2_alpha")
                || limit.kind() == crate::Key::literal("mp4_auxiliary_video") => {}
        _ => {
            caps.reason =
                Some(association.map_or_else(auxiliary_reason, |b| reason(b.role, b.valid)))
        }
    }
}

fn diagnostic(issue: Av2AlphaIssue) -> (&'static str, String) {
    use Av2AlphaIssue::*;
    match issue {
        Handler => (
            "MP4_AV2_ALPHA_HANDLER",
            "an AV2 alpha track requires an auxv handler".into(),
        ),
        MediaHeader => (
            "MP4_AV2_ALPHA_MEDIA_HEADER",
            "auxiliary video requires a vmhd media header".into(),
        ),
        TrackId => (
            "MP4_AV2_ALPHA_TRACK_ID",
            "zero or ambiguous auxiliary track identifier".into(),
        ),
        MissingPixels { description } => (
            "MP4_AV2_ALPHA_PIXI",
            format!(
                "stsd entry {description} has no direct pixi property to identify the auxiliary channel"
            ),
        ),
        InvalidDescription { description } => (
            "MP4_AV2_ALPHA_DESCRIPTION",
            format!("stsd entry {description} cannot establish the AV2 auxiliary channel"),
        ),
        MissingChannel { description } => (
            "MP4_AV2_ALPHA_CHANNEL",
            format!("stsd entry {description} does not identify an alpha channel"),
        ),
        ConflictingChannels { description } => (
            "MP4_AV2_ALPHA_CHANNEL",
            format!("stsd entry {description} mixes alpha and colour or depth channels"),
        ),
        MissingReference => (
            "MP4_AV2_ALPHA_REFERENCE",
            "no cdsc reference to a colour video track".into(),
        ),
        UnsupportedReference => (
            "MP4_AV2_ALPHA_REFERENCE",
            "auxl does not establish the AV2 cdsc association".into(),
        ),
        DuplicateReference => (
            "MP4_AV2_ALPHA_REFERENCE",
            "duplicate cdsc reference type or identifier".into(),
        ),
        MissingTarget { id } => (
            "MP4_AV2_ALPHA_TARGET",
            format!("no track or referenceable group for cdsc ID {id}"),
        ),
        AmbiguousTarget { id } => ("MP4_AV2_ALPHA_TARGET", format!("ambiguous cdsc ID {id}")),
        InvalidTarget { id } => (
            "MP4_AV2_ALPHA_TARGET",
            format!("cdsc ID {id} does not identify a distinct colour video track"),
        ),
        MultipleSources => (
            "MP4_AV2_ALPHA_DUPLICATE",
            "a colour track has more than one AV2 alpha source".into(),
        ),
        InvalidSource => (
            "MP4_AV2_ALPHA_SOURCE",
            "the linked AV2 alpha declaration is invalid".into(),
        ),
        ExpansionLimit => (
            "MP4_AV2_ALPHA_LIMIT",
            "AV2 alpha reference expansion limit exceeded".into(),
        ),
    }
}

pub(super) fn index(
    draft: &mut IngestDraft,
    init: PacketId,
    physical: &[TrackInventory],
    metadata: &[Mp4TrackInventory],
) {
    if !metadata.iter().any(|item| item.av2_alpha.is_some()) {
        return;
    }
    let first = draft.tracks.len();
    let mut ids = vec![None; metadata.len()];
    let mut broken = vec![false; metadata.len()];
    for (position, item) in physical.iter().enumerate() {
        if let Some(index) = item.movie_index {
            ids[index] = Some(TrackId((first + position) as u32));
            broken[index] = item.reference_error.is_some();
        }
    }
    for (index, item) in metadata.iter().enumerate() {
        let (Some(binding), Some(id)) = (&item.av2_alpha, ids[index]) else {
            continue;
        };
        if let Some(problem) = binding.issue {
            let (code, detail) = diagnostic(problem);
            issue(
                draft,
                init,
                None,
                code,
                format!("Track {}. {detail}", item.track_id),
            );
        }
        let related_tracks: Arc<[_]> = binding
            .related_tracks
            .iter()
            .filter_map(|&slot| ids[slot])
            .collect();
        // Compare the original fixed-point extents, including the TKHD
        // interpretation flag. No rotation or resampling is applied here.
        let header = |track: TrackId| physical[track.0 as usize - first].header.as_ref();
        let layout = header(id).map(Av2PairLayout::from);
        let compatible = match (binding.role, &*related_tracks) {
            (Av2AlphaRole::Colour, &[auxiliary]) => {
                layout.is_some() && layout == header(auxiliary).map(Av2PairLayout::from)
            }
            (Av2AlphaRole::Auxiliary, _) => true,
            _ => false,
        };
        draft.container_configs.mp4.av2_alpha.insert(
            id,
            Mp4Av2Alpha {
                role: binding.role,
                valid: binding.issue.is_none()
                    && !broken[index]
                    && !binding.related_tracks.iter().any(|&slot| broken[slot])
                    && related_tracks.len() == binding.related_tracks.len(),
                related_tracks,
                direct: compatible.then_some(Av2DirectBinding::Pending),
                layout,
                samples: Arc::default(),
                presented: None,
                visual_issues: Arc::default(),
                pending_ranges: Arc::default(),
            },
        );
    }
}

/// An active LCR can disprove an otherwise plausible declaration.
pub(super) fn invalidate(draft: &mut IngestDraft, track: TrackId) {
    let links = &mut draft.container_configs.mp4.av2_alpha;
    let Some(binding) = links.get(&track).filter(|b| b.valid) else {
        return;
    };
    let related = binding.related_tracks.clone();
    for id in std::iter::once(track).chain(related.iter().copied()) {
        if let Some(binding) = links.get_mut(&id) {
            binding.valid = false;
            if let Some(info) = &mut draft.tracks[id.0 as usize].container_info {
                info.capabilities.reason = Some(reason(binding.role, false));
            }
        }
    }
}

enum PlaneSample {
    Leading(super::SampleClock, u64),
    Output(Picture),
}

struct Picture {
    time: Av2PlaneTime<FrameId>,
    reconstructible: bool,
    visible: bool,
}

fn plane(draft: &IngestDraft, id: FrameId, released: &mut Vec<FrameId>) -> Option<PlaneSample> {
    let configs = &draft.container_configs;
    let frame = &draft.frames[id.0 as usize];
    let record = configs.mp4.frames.get(&id)?;
    if frame.codec != codecs::AV2
        || !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        || frame.is_corrupted
        || frame.is_error_propagated
        || record.gap_before
        || record.config.is_none()
        || record.status != Mp4DescriptionStatus::Supported
    {
        return None;
    }
    let assembly = &configs.video_assembly;

    let mut dimensions = None;
    let mut reconstructible = true;
    for instruction in assembly.for_record(id) {
        let FrameSyntax::Av2 { output, step, .. } = instruction.syntax else {
            return None;
        };
        if step == Av2DecodeStep::DiscardLeading {
            // MP4 carries one whole TU per sample. The codec discards it as a unit.
            return Some(PlaneSample::Leading(record.clock()?, record.dts_ns));
        }
        let trigger = SubUnitId(instruction.coded.start as u32);
        let (before, after) = assembly.implicit_outputs(trigger);
        for &unit in before {
            released.push(draft.sub_units.get(unit.0 as usize)?.frame_id);
        }
        // A SEF belongs to its own sample even if its pixels originated in
        // a hidden reconstruction in another sample.
        if output == Av2Output::ShowExisting
            && !matches!(
                assembly.av2_sources(trigger),
                Some(Av2FrameSources::ShowExisting(_))
            )
        {
            return None;
        }
        if output != Av2Output::NotOutput && dimensions.replace(instruction.display_size?).is_some()
        {
            return None;
        }
        if matches!(output, Av2Output::Immediate | Av2Output::ShowExisting) {
            released.push(id);
        }
        for &unit in after {
            released.push(draft.sub_units.get(unit.0 as usize)?.frame_id);
        }
        reconstructible &= instruction.reconstruction_supported;
    }
    // Pair the physical presentations before applying each track's edit.
    for &unit in assembly.av2_end_outputs(id).unwrap_or_default() {
        released.push(draft.sub_units.get(unit.0 as usize)?.frame_id);
    }
    let entry = configs
        .mp4
        .descriptions
        .get(&frame.track_id)?
        .get(record.source.description_index.checked_sub(1)? as usize)?;
    let Local::Av2(desc) = entry.local.as_ref()? else {
        return None;
    };
    // Keep excluded pictures in the decoder and release queues. Only
    // their actual composition partners can prove a common exclusion.
    let visible = match configs.mp4.video_projection(id, record) {
        None => true,
        Some(Mp4VideoProjection::EditList(Mp4VideoEdit::Excluded)) => false,
        Some(projection) if projection.has_visible_interval() => true,
        _ => return None,
    };
    Some(PlaneSample::Output(Picture {
        time: Av2PlaneTime {
            id,
            clock: record.clock()?,
            dts_ns: record.dts_ns,
            pts_ns: record.pts_ns,
            dimensions: dimensions?,
            aspect: desc.pasp.map_or((1, 1), |p| (p.h_spacing, p.v_spacing)),
            visual_groups: configs
                .mp4
                .visual_groups
                .get(&(frame.track_id, id))
                .cloned(),
        },
        reconstructible,
        visible,
    }))
}

/// Require one unambiguous pair at each composition instant. A shared
/// auxiliary is visited once for each colour sample it serves.
pub(super) fn pair_samples(
    draft: &mut IngestDraft,
    bytes: usize,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<()> {
    let links = &draft.container_configs.mp4.av2_alpha;
    if links.is_empty() {
        return Ok(());
    }
    let checkpoint = |observer: &mut dyn IndexObserver| {
        observer.checkpoint(IndexPhase::Reading {
            offset: bytes,
            bytes,
        })
    };
    let mut records = HashMap::<TrackId, Vec<FrameId>>::new();
    for (i, frame) in draft.frames.iter().enumerate() {
        if i.is_multiple_of(128) {
            checkpoint(observer)?;
        }
        if links.contains_key(&frame.track_id)
            && draft
                .container_configs
                .mp4
                .frames
                .get(&frame.id)
                .is_some_and(|r| r.clock().is_some())
        {
            records.entry(frame.track_id).or_default().push(frame.id);
        }
    }

    'track: for (&id, colour) in &records {
        let links = &draft.container_configs.mp4.av2_alpha;
        let link = &links[&id];
        let &[aux] = &*link.related_tracks else {
            continue;
        };
        if link.role != Av2AlphaRole::Colour
            || !link.valid
            || link.direct.is_none()
            || !links
                .get(&aux)
                .is_some_and(|l| l.role == Av2AlphaRole::Auxiliary && l.valid && l.direct.is_some())
        {
            continue;
        }
        // A later fragment can stop either track at a matching prefix.
        // Pairing may only lift the ordinary alpha restriction, never an
        // essential sample group or another independent track failure.
        if ![id, aux].into_iter().all(|track| {
            let info = draft.tracks[track.0 as usize].container_info.as_ref();
            matches!(info.and_then(|i| i.capabilities.reason.as_ref()),
                Some(TrackCapabilityReason::PreviewLimit(limit))
                    if limit.kind() == crate::Key::literal("mp4_av2_alpha"))
        }) {
            continue;
        }
        let Some(alpha) = records.get(&aux).filter(|a| a.len() == colour.len()) else {
            continue;
        };
        let mut reconstructible = true;
        let mut has_visible_picture = false;
        let mut timeline = Av2PairTimeline::default();
        let mut colour_outputs = Vec::new();
        let mut alpha_outputs = Vec::new();
        let mut presented = None;
        let mut visual_issues = HashMap::new();
        let in_decode_order = || alpha.iter().copied().map(Some).collect::<Vec<_>>();
        let mut pending_ranges = Vec::new();
        let mut pending_start = None;
        let mp4 = &draft.container_configs.mp4;
        let mut pairs = Vec::with_capacity(colour.len());
        for (i, (&c, &a)) in colour.iter().zip(alpha).enumerate() {
            if i.is_multiple_of(128) {
                checkpoint(observer)?;
            }
            // Preserve the physical association even without a display.
            pairs.push((c, a));
            let (left, right) =
                match plane(draft, c, &mut colour_outputs).zip(plane(draft, a, &mut alpha_outputs))
                {
                    Some((PlaneSample::Output(l), PlaneSample::Output(r))) => (l, r),
                    Some((PlaneSample::Leading(l, ld), PlaneSample::Leading(r, rd)))
                        if ld == rd =>
                    {
                        if timeline.discard_leading(l, r).is_err() {
                            continue 'track;
                        }
                        presented.get_or_insert_with(in_decode_order)[i] = None;
                        continue;
                    }
                    _ => continue 'track,
                };
            let Ok(outputs) = timeline.push(
                left.time,
                right.time,
                colour_outputs.drain(..),
                alpha_outputs.drain(..),
            ) else {
                continue 'track;
            };
            for pair in outputs {
                let (video, mask) = (pair.colour, pair.alpha);
                if let Some(issue) = pair.visual_issue {
                    visual_issues.insert(video, issue);
                }
                let (v, m) = (&mp4.frames[&video], &mp4.frames[&mask]);
                if v.init != m.init || !mp4.same_presentation(video, mask) {
                    continue 'track;
                }
                // Most streams are already in lockstep. Only reordered
                // output needs a lookup in the earlier decode prefix.
                let index = if video == c {
                    i
                } else {
                    let Ok(index) = colour[..i].binary_search(&video) else {
                        continue 'track;
                    };
                    index
                };
                if alpha[index] != mask {
                    presented.get_or_insert_with(in_decode_order)[index] = Some(mask);
                }
            }
            if timeline.is_complete() {
                if let Some(start) = pending_start.take() {
                    pending_ranges.push((start, c));
                }
            } else {
                pending_start.get_or_insert(c);
            }
            reconstructible &= left.reconstructible && right.reconstructible;
            has_visible_picture |= left.visible;
        }
        if !has_visible_picture || timeline.finish().is_err() {
            continue;
        }
        let Some(info) = &mut draft.tracks[id.0 as usize].container_info else {
            continue;
        };
        let caps = &mut info.capabilities;
        let binding = draft.container_configs.mp4.av2_alpha.get_mut(&id).unwrap();
        binding.samples = pairs.into();
        binding.presented = presented.map(Into::into);
        binding.visual_issues = Arc::new(visual_issues);
        binding.pending_ranges = pending_ranges.into();
        // This is a paired local file capability. A one-track transport
        // cannot deliver the same picture.
        if reconstructible {
            caps.preview_compatible = true;
            caps.reason = None;
        }
    }
    Ok(())
}
