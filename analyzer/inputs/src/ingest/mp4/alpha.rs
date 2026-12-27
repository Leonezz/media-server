//! Translate a single initialization's resolved AV2 associations into
//! session track identities. Never join by tkhd ID across initializations.

use std::sync::Arc;

use analyzer_core::model::PreviewLimit;
use mp4_adapter::inventory::Mp4TrackInventory;
use mp4_formats::boxes::{Av2AlphaIssue, Av2AlphaRole, moov::TrackInventory};

use super::inventory::issue;
use crate::{MediaTrack, PacketId, TrackCapabilityReason, TrackId, ingest::IngestDraft};

/// A colour track can be linked to at most one AV2 alpha track. An alpha
/// track may serve several colour tracks. Validity covers the declaration,
/// not timing, frame correspondence or support for joint decoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp4Av2Alpha {
    pub role: Av2AlphaRole,
    pub related_tracks: Arc<[TrackId]>,
    pub valid: bool,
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
        draft.container_configs.mp4.av2_alpha.insert(
            id,
            Mp4Av2Alpha {
                role: binding.role,
                valid: binding.issue.is_none()
                    && !broken[index]
                    && !binding.related_tracks.iter().any(|&slot| broken[slot])
                    && related_tracks.len() == binding.related_tracks.len(),
                related_tracks,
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
