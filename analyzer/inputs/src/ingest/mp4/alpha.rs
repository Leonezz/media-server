//! Translate a single initialization's resolved AV2 associations into
//! session track identities. Never join by tkhd ID across initializations.

use std::{collections::HashMap, sync::Arc};

use analyzer_core::model::PreviewLimit;
use codec_av2::assembly::Av2Output;
use mp4_adapter::inventory::Mp4TrackInventory;
use mp4_formats::boxes::{Av2AlphaIssue, Av2AlphaRole, TrackHeaderFlags, moov::TrackInventory};

use super::{Mp4DescriptionStatus, Mp4Record, Mp4VideoEdit, description::Local, inventory::issue};
use crate::{
    AnalyzerResult, FrameId, FrameKind, IndexObserver, IndexPhase, MediaTrack, PacketId,
    TrackCapabilityReason, TrackId, codecs,
    ingest::{IngestDraft, elementary::FrameSyntax},
};

/// A colour track can be linked to at most one AV2 alpha track. An alpha
/// track may serve several colour tracks. Validity covers the declaration,
/// not timing, frame correspondence or support for joint decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Av2Alpha {
    pub role: Av2AlphaRole,
    pub related_tracks: Arc<[TrackId]>,
    pub valid: bool,
    // A valid declaration alone is insufficient for pixel correspondence.
    pub(super) compatible: bool,
    samples: Arc<[(FrameId, FrameId)]>,
}

impl Mp4Av2Alpha {
    /// The original auxiliary record for a colour sample in a fully
    /// matched file. A live prefix cannot establish this correspondence.
    pub fn auxiliary_sample(&self, colour: FrameId) -> Option<FrameId> {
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
        let compatible = match (binding.role, &*related_tracks) {
            (Av2AlphaRole::Colour, &[auxiliary]) => {
                header(id).zip(header(auxiliary)).is_some_and(|(a, b)| {
                    a.matrix == b.matrix
                        && a.width_fixed == b.width_fixed
                        && a.height_fixed == b.height_fixed
                        && (a.full_header.flags ^ b.full_header.flags)
                            & TrackHeaderFlags::SIZE_IS_ASPECT_RATIO
                            == 0
                })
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
                compatible,
                samples: Arc::default(),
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

struct Picture<'a> {
    record: &'a Mp4Record,
    size: (u32, u32),
    aspect: (u32, u32),
    edit: Option<Mp4VideoEdit>,
    reconstructible: bool,
}

fn picture(draft: &IngestDraft, id: FrameId) -> Option<Picture<'_>> {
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
    let mut instructions = configs.video_assembly.for_record(id);
    let instruction = instructions.next()?;
    if instructions.next().is_some()
        || !matches!(
            instruction.syntax,
            FrameSyntax::Av2 {
                output: Av2Output::Immediate,
                ..
            }
        )
    {
        return None;
    }
    let entry = configs
        .mp4
        .descriptions
        .get(&frame.track_id)?
        .get(record.source.description_index.checked_sub(1)? as usize)?;
    let Local::Av2(desc) = entry.local.as_ref()? else {
        return None;
    };
    let edit = configs.mp4.aligned_video_edit(id, record);
    if !matches!(
        edit,
        None | Some(Mp4VideoEdit::Visible {
            end_ns: Some(_),
            ..
        })
    ) {
        return None;
    }
    Some(Picture {
        record,
        size: instruction.display_size?,
        aspect: desc.pasp.map_or((1, 1), |p| (p.h_spacing, p.v_spacing)),
        edit,
        reconstructible: instruction.reconstruction_supported,
    })
}

impl Picture<'_> {
    fn matches(&self, other: &Self) -> bool {
        let (c, a) = (self.record, other.record);
        c.init == a.init
            && c.dts_ns == a.dts_ns
            && c.pts_ns == a.pts_ns
            && c.clock()
                .zip(a.clock())
                .is_some_and(|(c, a)| mp4_adapter::matching_av2_sample_clocks(c, a))
            && self.edit == other.edit
            && self.size == other.size
            && u64::from(self.aspect.0) * u64::from(other.aspect.1)
                == u64::from(other.aspect.0) * u64::from(self.aspect.1)
    }
}

/// Require one unambiguous immediately displayed pair at each source time.
/// Work is linear in the number of indexed samples, including when one
/// auxiliary track is shared by several colour tracks.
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
            || !link.compatible
            || !links
                .get(&aux)
                .is_some_and(|l| l.role == Av2AlphaRole::Auxiliary && l.valid && l.compatible)
        {
            continue;
        }
        let Some(alpha) = records.get(&aux).filter(|a| a.len() == colour.len()) else {
            continue;
        };
        let mut reconstructible = true;
        let mut last = None;
        let mut pairs = Vec::with_capacity(colour.len());
        for (i, (&c, &a)) in colour.iter().zip(alpha).enumerate() {
            if i.is_multiple_of(128) {
                checkpoint(observer)?;
            }
            let Some((left, right)) = picture(draft, c).zip(picture(draft, a)) else {
                continue 'track;
            };
            let Some(clock) = left.record.clock() else {
                continue 'track;
            };
            if last.is_some_and(|(dts, pts)| clock.dts <= dts || clock.pts() <= pts)
                || !left.matches(&right)
            {
                continue 'track;
            }
            reconstructible &= left.reconstructible && right.reconstructible;
            last = Some((clock.dts, clock.pts()));
            pairs.push((c, a));
        }
        let Some(info) = &mut draft.tracks[id.0 as usize].container_info else {
            continue;
        };
        let caps = &mut info.capabilities;
        if !matches!(&caps.reason, Some(TrackCapabilityReason::PreviewLimit(limit))
                if limit.kind() == crate::Key::literal("mp4_av2_alpha"))
        {
            continue;
        }
        draft
            .container_configs
            .mp4
            .av2_alpha
            .get_mut(&id)
            .unwrap()
            .samples = pairs.into();
        // This is a paired local file capability. A one-track transport
        // cannot deliver the same picture.
        if reconstructible {
            caps.preview_compatible = true;
            caps.reason = None;
        }
    }
    Ok(())
}
