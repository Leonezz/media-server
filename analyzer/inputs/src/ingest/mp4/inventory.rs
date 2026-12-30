//! One physical sample index per logical ISO BMFF stream. Playback may
//! select a subset. Neither delivery nor codec admission owns this index.
use crate::Movie;
use crate::index::BuiltinSession;
use analyzer_core::presentation::DisplayEventId;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::Arc,
};
use yams_diagnostics::ResultExt;

use crate::video::Bindings;
use media_core::sample::{SamplePayload, SampleSource, SourceSpan};
use mp4_adapter::{
    demux::{Mp4BoxLocation, SampleInterpreter, declared_duration},
    errors::Mp4AdapterError,
    fragment::{TrackFragmentDefaults, TrackSample, index_fragment_with_visual_groups},
    inventory::{Mp4TrackInventory, VisualGroupDefaults, inventory_moov_tracks},
    timeline::{index_track_samples, ticks_to_ns},
    track::DecodedTrackConfig,
};
use mp4_formats::{
    boxes::{Av2AlphaRole, HandlerType, TrackExtendsBox, moov::MovieInventory as Moov},
    fourcc::FourCC,
    header::BoxHeader,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use super::{
    Captured, LocatedFrame, Mp4Description, Mp4DescriptionStatus, Mp4Indexer, Mp4Record, Track,
    description, span_in,
};
use crate::{
    AnalysisSession, AnalyzerResult, ByteSource, CodecKind, DiagnosticId, DiagnosticIssue,
    DiagnosticSeverity, FrameId, FrameKind, IndexObserver, IndexPhase, MediaFrame, MediaTrack,
    PacketId, SubUnitId, TrackCapabilities, TrackCapabilityReason, TrackContainerInfo, TrackFlags,
    TrackId, TrackKind, ingest::IngestDraft,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mp4BoxPosition {
    pub stream: PacketId,
    pub init: Option<PacketId>,
    pub epoch: Option<u64>,
    pub offset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleSync {
    pub is_sync: bool,
    /// False for the implicit all-sync rule or unspecified fragment flags.
    pub explicit: bool,
}

impl From<&TrackSample> for SampleSync {
    fn from(sample: &TrackSample) -> Self {
        Self {
            is_sync: sample.sample.is_sync,
            explicit: sample.flags_explicit,
        }
    }
}

pub trait MovieInventory {
    /// Includes mixed-description tracks. The clip planner verifies the
    /// selected sample range and its actual description at each switch.
    fn mp4_av2_tracks(&self) -> impl Iterator<Item = &crate::MediaTrack>;
    /// A linked track requires its counterpart even when the declaration is damaged.
    fn mp4_av2_alpha(&self, track: TrackId) -> Option<&super::Mp4Av2Alpha>;
    /// AV2-ISOBMFF §3.5.1.2 evidence at the original composition sample.
    fn mp4_av2_embedded_alpha(&self, sample: FrameId) -> Option<&super::Mp4Av2EmbeddedAlpha>;
    /// Resolve an embedded plane by its composition instruction. The trigger
    /// alone cannot identify the mask of a delayed presentation.
    fn mp4_av2_plane(&self, display: DisplayEventId) -> super::Mp4Av2Plane;
    /// Match the displayed colour sample to its opacity plane only when
    /// both samples' visual properties can be applied by the preview.
    fn mp4_av2_preview_alpha(&self, colour: FrameId) -> Option<FrameId>;
    /// Mask for the default preview of a visible record, or for the
    /// reconstruction itself when it has no local release.
    fn mp4_av2_default_alpha(&self, record: FrameId) -> Option<FrameId>;
    fn mp4_box_position(&self, packet: PacketId) -> Option<Mp4BoxPosition>;
    fn mp4_descriptions(&self, id: TrackId) -> &[Mp4Description];
    fn mp4_description(&self, id: FrameId) -> Option<&Mp4Description>;
}

impl super::Mp4Records {
    pub(crate) fn paired_clip_end(&self, track: TrackId, end: FrameId) -> FrameId {
        self.av2_alpha
            .get(&track)
            .map_or(end, |link| link.clip_end(end))
    }

    pub(crate) fn is_paired_auxiliary(&self, track: TrackId) -> bool {
        self.av2_alpha.get(&track).is_some_and(|link| {
            link.role == Av2AlphaRole::Auxiliary
                && link.valid
                && link.related_tracks.iter().any(|id| {
                    self.av2_alpha
                        .get(id)
                        .is_some_and(super::Mp4Av2Alpha::paired)
                })
        })
    }
}

impl MovieInventory for AnalysisSession {
    fn mp4_av2_alpha(&self, track: TrackId) -> Option<&super::Mp4Av2Alpha> {
        self.builtin()?.container_configs.mp4.av2_alpha.get(&track)
    }

    fn mp4_av2_embedded_alpha(&self, sample: FrameId) -> Option<&super::Mp4Av2EmbeddedAlpha> {
        self.builtin()?
            .container_configs
            .mp4
            .embedded_alpha
            .get(&sample)?
            .binding()
    }

    fn mp4_av2_plane(&self, display: DisplayEventId) -> super::Mp4Av2Plane {
        use super::Mp4Av2Plane::*;
        use analyzer_core::presentation::AuxiliaryPlane;
        let graph = self.presentation();
        let Some(action) = graph.display_instruction(display) else {
            return Independent;
        };
        let association = self
            .builtin()
            .and_then(|s| s.container_configs.mp4.embedded_alpha.get(&action.record));
        if let Some(role) = graph.auxiliary_plane(display) {
            if role == AuxiliaryPlane::Alpha
                && association.is_some_and(|link| link.binding().is_none())
            {
                return MissingOrAmbiguousOpacity;
            }
            return Auxiliary(role);
        }
        let Some(association) = association else {
            return Independent;
        };
        let Some(binding) = association.binding() else {
            return MissingOrAmbiguousOpacity;
        };
        let Some(first) = action.units.first() else {
            return MissingOrAmbiguousOpacity;
        };
        if !binding.colour.contains(first) {
            return Independent;
        }
        // The physical association covers the complete sample. Only an explicit
        // AV2 §F.3.2 exclusion can remove a candidate from this presentation.
        let assembly = crate::ingest::elementary::assemblies(self);
        let unique = |members: &[SubUnitId]| {
            let mut kept = members
                .iter()
                .copied()
                .filter(|&id| !assembly.is_some_and(|index| index.av2_point_excludes(id)));
            let first = kept.next()?;
            kept.next().is_none().then_some(first)
        };
        if !binding.aligned_raster
            || self
                .mp4_record(action.record)
                .is_none_or(|r| r.status != Mp4DescriptionStatus::Supported)
            || unique(&binding.colour) != Some(*first)
            || self.mp4_av2_alpha(action.track).is_some()
            || matches!(
                self.track_capabilities(action.track)
                    .and_then(|c| c.reason.as_ref()),
                Some(TrackCapabilityReason::UnsupportedEssentialGroup { .. })
            )
            || self.mp4_visual_group_conflict(action.track).is_some()
            || self
                .mp4_visual_groups(action.record)
                .is_some_and(|g| g.unsupported.is_some())
            || self
                .mp4_video_projection(action.record)
                .is_some_and(|edit| !edit.has_visible_interval())
        {
            return MissingOrAmbiguousOpacity;
        }
        // §3.5.1.2 may identify multiple ALPHA_AUX layers for one view.
        // Only this sample's output instructions can resolve a sparse mask.
        let Some(alpha) = unique(&binding.opacity) else {
            return MissingOrAmbiguousOpacity;
        };
        // ISO/IEC 14496-12 §§10.9–10.10 assign pasr and casg to the
        // sample. A differently sized mask cannot be aligned by changing
        // the aspect ratio or cropping the composed picture.
        let size = |a| assembly?.for_action(a)?.display_size;
        graph
            .action_for_unit(alpha)
            .filter(|mask| {
                mask.record == action.record && size(action).is_some_and(|s| size(mask) == Some(s))
            })
            .and_then(|a| graph.instruction_display(a.id))
            .filter(|e| {
                graph.auxiliary_plane(e.id) == Some(AuxiliaryPlane::Alpha)
                    && self.display_clock_record(e.id) == Some(action.record)
            })
            .map_or(MissingOrAmbiguousOpacity, |event| Colour {
                opacity: event.id,
            })
    }

    fn mp4_av2_preview_alpha(&self, colour: FrameId) -> Option<FrameId> {
        let track = self.frame(colour)?.track_id;
        let link = self.mp4_av2_alpha(track)?;
        if link.visual_issue(colour).is_some() {
            return None;
        }
        let mask = link.auxiliary_sample(colour)?;
        let auxiliary = self.frame(mask)?.track_id;
        // Keep the physical pair for inspection and range-specific export
        // diagnostics even when its visual mapping prevents composition.
        let supported = |track, id| {
            self.mp4_video_projection(id)
                .is_none_or(super::Mp4VideoProjection::has_visible_interval)
                && self.mp4_visual_group_conflict(track).is_none()
        };
        (supported(track, colour) && supported(auxiliary, mask)).then_some(mask)
    }

    fn mp4_av2_default_alpha(&self, record: FrameId) -> Option<FrameId> {
        // Only an explicit display selection can start on a decode-only
        // sample outside an edit and use a visible picture it released.
        if self
            .mp4_video_projection(record)
            .is_some_and(|edit| !edit.has_visible_interval())
        {
            return None;
        }
        let colour = match self.presentation().default_display(record) {
            Some(event) => self.display_clock_record(event.id)?,
            None => record,
        };
        self.mp4_av2_preview_alpha(colour)
    }

    fn mp4_av2_tracks(&self) -> impl Iterator<Item = &crate::MediaTrack> {
        self.tracks.iter().filter(|track| {
            track.kind == crate::TrackKind::Video
                && self
                    .mp4_descriptions(track.id)
                    .iter()
                    .any(|d| d.codec == crate::codecs::AV2)
        })
    }

    fn mp4_box_position(&self, packet: PacketId) -> Option<Mp4BoxPosition> {
        self.builtin()?
            .container_configs
            .mp4
            .positions
            .get(&packet)
            .copied()
    }

    /// Original one-based stsd order, including damaged and unsupported entries.
    fn mp4_descriptions(&self, id: TrackId) -> &[Mp4Description] {
        self.builtin()
            .map(|s| &s.container_configs.mp4.descriptions)
            .and_then(|descriptions| descriptions.get(&id))
            .map_or(&[], AsRef::as_ref)
    }

    fn mp4_description(&self, id: FrameId) -> Option<&Mp4Description> {
        let entries = self.mp4_descriptions(self.frame(id)?.track_id);
        let slot = self
            .mp4_record(id)?
            .source
            .description_index
            .checked_sub(1)?;
        entries.get(slot as usize)
    }
}

pub(super) fn sap_issue(
    draft: &mut IngestDraft,
    packet: PacketId,
    frame: Option<FrameId>,
    track: u32,
    error: mp4_adapter::inventory::SapGroupError,
) {
    issue(
        draft,
        packet,
        frame,
        "MP4_AV2_SAP",
        format!(
            "Track {track}, {}[{}]. {}",
            error.box_type, error.index, error.reason
        ),
    );
}

pub(super) fn issue(
    draft: &mut IngestDraft,
    packet: PacketId,
    frame_id: Option<FrameId>,
    code: &'static str,
    detail: String,
) {
    let issues = &mut draft.container_configs.issues;
    issues.push(DiagnosticIssue {
        evidence: None,
        id: DiagnosticId(issues.len() as u32),
        severity: if matches!(
            code,
            "MP4_UNSUPPORTED_DESCRIPTION"
                | "MP4_UNSUPPORTED_ESSENTIAL_GROUP"
                | "MP4_ENCRYPTED_DESCRIPTION"
                | "MP4_SYNC_CONFLICT"
                | "MP4_UNSUPPORTED_TRACKS"
                | "MP4_MISSING_INIT"
                | "MP4_EAC3_PARTIAL_SAMPLE"
                | "MP4_FTYP_BUDGET"
                | "MP4_AV2_UNRESOLVED"
        ) {
            DiagnosticSeverity::Warning
        } else {
            DiagnosticSeverity::Error
        },
        title: code.replace('_', " "),
        code: code.into(),
        detail,
        packet_id: Some(packet),
        frame_id,
        timestamp_ms: None,
        measured_ms: None,
        threshold_ms: None,
    });
}

pub(super) fn reason(error: &(impl Diagnostic + std::error::Error + 'static)) -> String {
    DiagnosticReport::capture(error)
        .with_fallback(error.diagnostic_or("mp4.inventory"))
        .to_string()
}

fn format_fourcc(bytes: [u8; 4]) -> String {
    mp4_formats::fourcc::FourCC::new(bytes).to_string()
}

fn map_inventory_reason(
    reason: &mp4_adapter::inventory::Mp4TrackCapabilityReason,
) -> TrackCapabilityReason {
    use mp4_adapter::inventory::Mp4TrackCapabilityReason as R;
    match reason {
        R::AuxiliaryVideo => super::alpha::auxiliary_reason(),
        R::Av2Alpha { role, valid } => super::alpha::reason(*role, *valid),
        R::Encrypted {
            sample_entry,
            original_format,
        } => TrackCapabilityReason::Encrypted {
            sample_entry: sample_entry.to_string(),
            original_format: original_format.map(|cc| cc.to_string()),
        },
        R::UnknownHandler { handler } => TrackCapabilityReason::UnknownHandler {
            handler: handler.to_string(),
        },
        R::EmptySampleDescription => TrackCapabilityReason::EmptySampleDescription,
        R::UnsupportedEsdsObjectType {
            object_type_indication,
        } => TrackCapabilityReason::UnsupportedEsdsObjectType {
            object_type_indication: *object_type_indication,
        },
        R::UnsupportedSampleEntry { fourcc } => TrackCapabilityReason::UnsupportedSampleEntry {
            fourcc: fourcc.to_string(),
        },
        R::UnsupportedEssentialGroup { grouping_type } => {
            TrackCapabilityReason::UnsupportedEssentialGroup {
                grouping_type: grouping_type.to_string(),
            }
        }
        R::HandlerSampleEntryMismatch {
            handler,
            sample_entry,
        } => TrackCapabilityReason::HandlerSampleEntryMismatch {
            handler: handler.to_string(),
            sample_entry: sample_entry.to_string(),
        },
        R::InvalidDecoderConfig { code } => {
            TrackCapabilityReason::InvalidDecoderConfig { code: code.clone() }
        }
        R::SkippedByPlaybackSelection => TrackCapabilityReason::SkippedByPlaybackSelection,
        R::EmptyTrack => TrackCapabilityReason::EmptyTrack,
        R::NoMediaFragmentsYet => TrackCapabilityReason::NoMediaFragmentsYet,
    }
}

pub(super) fn track_label(name: &str, track_id: impl std::fmt::Display, init: PacketId) -> String {
    format!("{name} · Track {track_id} · moov #{}", init.0)
}

fn media_track(
    video: Bindings,
    id: TrackId,
    init_packet: PacketId,
    inv: &Mp4TrackInventory,
    trak_byte_range: Range<usize>,
    stsd_byte_range: Option<Range<usize>>,
) -> MediaTrack {
    let kind = match inv.kind {
        mp4_adapter::inventory::Mp4TrackKind::Video => TrackKind::Video,
        mp4_adapter::inventory::Mp4TrackKind::Audio => TrackKind::Audio,
        mp4_adapter::inventory::Mp4TrackKind::Unknown => TrackKind::Unknown,
    };
    let codec = description::map_inventory_codec(&inv.codec, video);
    let name =
        if inv.av2_alpha.as_ref().is_some_and(|b| {
            b.role == mp4_formats::boxes::Av2AlphaRole::Auxiliary && b.issue.is_none()
        }) {
            "AV2 alpha"
        } else if inv.handler_fourcc == FourCC::AUXV.0 {
            "Auxiliary video"
        } else if kind == TrackKind::Unknown {
            "Unknown track"
        } else {
            codec.short_name()
        };
    let label = track_label(name, inv.track_id, init_packet);
    MediaTrack {
        id,
        kind,
        codec,
        label,
        timescale: inv.timescale,
        decoder_config: None,
        width: inv.width,
        height: inv.height,
        sample_rate: inv.sample_rate,
        channels: inv.channels,
        source_track_id: Some(inv.track_id),
        init_packet: Some(init_packet),
        container_info: Some(TrackContainerInfo {
            handler_fourcc: format_fourcc(inv.handler_fourcc),
            handler_name: inv.handler_name.clone(),
            sample_entry_fourcc: inv.sample_entry_fourcc.map(format_fourcc),
            esds_object_type_indication: inv.esds_object_type_indication,
            language: inv.language.clone(),
            flags: Some(TrackFlags {
                raw: inv.flags.raw,
                enabled: inv.flags.enabled,
                in_movie: inv.flags.in_movie,
                in_preview: inv.flags.in_preview,
            }),
            alternate_group: Some(inv.alternate_group),
            declared_duration_ticks: inv.duration_ticks,
            declared_duration_ms: inv.duration_ms,
            declared_sample_count: Some(inv.sample_count),
            encrypted: inv.encrypted,
            capabilities: TrackCapabilities {
                discovered: inv.capabilities.discovered,
                demux_supported: inv.capabilities.demux_supported,
                indexed: false,
                syntax_inspectable: inv.capabilities.syntax_inspectable,
                preview_compatible: false,
                reason: inv.capabilities.reason.as_ref().map(map_inventory_reason),
            },
            trak_byte_range: Some(trak_byte_range),
            stsd_byte_range,
        }),
    }
}

#[derive(Clone, Copy)]
struct MediaExtent {
    packet: PacketId,
    start: u64,
    payload: u64,
    end: u64,
}

impl MediaExtent {
    fn contains(&self, item: &TrackSample) -> bool {
        let sample = item.sample;
        sample.file_offset >= self.payload
            && sample
                .file_offset
                .checked_add(u64::from(sample.size))
                .is_some_and(|n| n <= self.end)
    }
}

struct PendingSample {
    ready_at: u64,
    order: usize,
    item: TrackSample,
}

#[derive(Default)]
pub struct Mp4Stream {
    indexer: Mp4Indexer,
    stream: Option<PacketId>,
    // Only the latest explicit ftyp scopes the following initialization.
    // Check it once, when an AV2 entry actually needs its brand.
    pending_ftyp: Option<(PacketId, Range<usize>)>,
    init: Option<PacketId>,
    epoch: Option<u64>,
    defaults: HashMap<u32, TrackFragmentDefaults>,
    visual_groups: HashMap<u32, VisualGroupDefaults>,
    readers: HashMap<u32, SampleInterpreter>,
    non_local: HashSet<(u32, u32)>,
    opaque_parameter_slots: HashSet<(u32, u32)>,
    trex: Vec<TrackExtendsBox>,
    fragment: Option<PacketId>,
    pending: Vec<PendingSample>,
    // Only backward references need to remember an earlier mdat. Never hold sample bytes.
    earlier: BTreeMap<u64, Option<MediaExtent>>,
    shift: Option<i128>,
    trailing_gaps: HashSet<u32>,
    flat_senc:
        HashMap<u32, std::collections::VecDeque<mp4_formats::boxes::cenc::SampleEncryptionEntry>>,
    frag_senc:
        HashMap<u32, std::collections::VecDeque<mp4_formats::boxes::cenc::SampleEncryptionEntry>>,
}

impl Mp4Stream {
    fn open(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        init: PacketId,
        payload: Bytes,
        epoch: Option<u64>,
    ) -> AnalyzerResult<()> {
        *self = Self {
            epoch,
            stream: self.stream,
            pending_ftyp: self.pending_ftyp.take(),
            ..Self::default()
        };
        let inventory = match Moov::read(payload.clone()) {
            Ok(movie) => movie,
            Err(error) => {
                issue(draft, init, None, "MP4_INVALID_INIT", reason(&error));
                return Ok(());
            }
        };
        self.init = Some(init);
        let movie = inventory.movie;
        let metadata = inventory_moov_tracks(&movie);
        super::alpha::index(draft, init, &inventory.tracks, &metadata);
        let first_track = draft.tracks.len();
        let mut supported = false;
        let packet_range = draft.packets[init.0 as usize].byte_range.clone();
        let base = packet_range.end - payload.len();
        let header_size = (base - packet_range.start) as u64;
        let absolute = |r: &Range<usize>| base + r.start..base + r.end;
        let mut ids = HashSet::new();
        let duplicates = inventory
            .tracks
            .iter()
            .filter_map(|t| t.header.as_ref())
            .map(|h| h.track_id)
            .filter(|&id| !ids.insert(id))
            .collect::<HashSet<_>>();
        let mut flat = Vec::new();
        for item in inventory.tracks {
            let id = TrackId(draft.tracks.len() as u32);
            let track_id = item.header.as_ref().map(|h| h.track_id);
            if let Some(error) = item.reference_error {
                issue(
                    draft,
                    init,
                    None,
                    "MP4_INVALID_TRACK_REFERENCE",
                    format!("Track {}. {}", id.0, reason(&error)),
                );
            }
            let mut descriptions = Vec::with_capacity(item.entries.len());
            let trak = item.movie_index.map(|i| &movie.tracks[i]);
            let handler = trak.map(|t| t.mdia.hdlr.handler_type);
            let mut avc_hevc_only = !item.entries.is_empty();
            let (reader, failures) = match trak {
                Some(track) => {
                    let (reader, errors) = SampleInterpreter::new(
                        &movie,
                        track,
                        &payload,
                        header_size,
                        packet_range.start as u64,
                    );
                    (Some(reader), errors)
                }
                None => (None, Vec::new()),
            };
            for (slot, extent) in item.entries.into_iter().enumerate() {
                let index = slot as u32 + 1;
                let entry = trak.and_then(|t| t.mdia.minf.stbl.stsd.entries.get(slot));
                if entry.is_some_and(super::av2::uses_av2)
                    && let Some((packet, payload)) = self.pending_ftyp.take()
                {
                    super::av2::check_brand(draft, bytes, packet, payload)?;
                }
                let decoded = reader.as_ref().and_then(|r| r.description(index));
                let (codec, admission) = description::classify(
                    &extent,
                    entry,
                    handler,
                    decoded,
                    failures.get(slot).and_then(Option::as_ref),
                    draft.container_configs.video,
                );
                let (status, local, local_error) = match admission {
                    description::Admission::Standard(status) => (status, None, None),
                    description::Admission::File(Ok(local)) => {
                        (Mp4DescriptionStatus::Supported, Some(local), None)
                    }
                    description::Admission::File(Err(error)) => {
                        (Mp4DescriptionStatus::Invalid, None, Some(error))
                    }
                };
                if status == Mp4DescriptionStatus::NonLocal
                    && let Some(id) = track_id
                {
                    self.non_local.insert((id, index));
                }
                let avc_or_hevc = handler == Some(HandlerType::Video)
                    && description::is_avc_or_hevc(extent.format, entry);
                avc_hevc_only &= avc_or_hevc;
                if avc_or_hevc
                    && status != Mp4DescriptionStatus::Supported
                    && let Some(id) = track_id
                {
                    self.opaque_parameter_slots.insert((id, index));
                }
                let code = match status {
                    Mp4DescriptionStatus::Supported => None,
                    Mp4DescriptionStatus::NonLocal => Some("MP4_NON_LOCAL_DATA"),
                    Mp4DescriptionStatus::Unsupported => Some("MP4_UNSUPPORTED_DESCRIPTION"),
                    Mp4DescriptionStatus::Encrypted => Some("MP4_ENCRYPTED_DESCRIPTION"),
                    Mp4DescriptionStatus::Invalid => Some("MP4_INVALID_DESCRIPTION"),
                };
                if let Some(code) = code {
                    let detail = extent
                        .error
                        .as_ref()
                        .map(reason)
                        .or_else(|| local_error.as_ref().map(reason))
                        .or_else(|| failures.get(slot).and_then(Option::as_ref).map(reason))
                        .unwrap_or_default();
                    issue(
                        draft,
                        init,
                        None,
                        code,
                        format!(
                            "Track {track_id:?}, stsd #{index} ({}), byte {}. {detail}",
                            extent.format,
                            base + extent.range.start
                        ),
                    );
                }
                let record = reader
                    .as_ref()
                    .and_then(|r| r.record(index))
                    .map(|span| span_in(&draft.packets[init.0 as usize], span))
                    .transpose()?;
                // Samples name an stsd slot, even when a later in-band
                // parameter update changes the active decoder generation.
                if status == Mp4DescriptionStatus::Supported
                    && let Some(DecodedTrackConfig::Video {
                        codec,
                        nalu_len_size: Some(width),
                        ..
                    }) = decoded
                    && let Some(field) = crate::video::length_width_field(*codec)
                    && let Some(media) = &record
                {
                    draft
                        .container_configs
                        .framing
                        .get_or_insert_default()
                        .define_width(
                            crate::DescriptionId {
                                packet: init,
                                track: id,
                                entry: index,
                            },
                            field,
                            media.clone(),
                            *width,
                        );
                }
                descriptions.push(Mp4Description {
                    index,
                    format: extent.format.0,
                    range: absolute(&extent.range),
                    record,
                    status,
                    color: entry.and_then(description::color),
                    local,
                    codec,
                });
            }
            let number = track_id.map_or_else(|| "?".into(), |i| i.to_string());
            // A malformed trak occupies its own UI row. Only successfully
            // parsed tracks have an index into the compact MovieBox.
            let mut track = if let Some(i) = item.movie_index {
                media_track(
                    draft.container_configs.video,
                    id,
                    init,
                    &metadata[i],
                    absolute(&item.range),
                    item.stsd_range.as_ref().map(absolute),
                )
            } else {
                let header = item.header.as_ref();
                let handler = item.handler.as_ref();
                let kind = match handler.map(|h| h.handler_type) {
                    Some(HandlerType::Video) => TrackKind::Video,
                    Some(HandlerType::Audio) => TrackKind::Audio,
                    _ => TrackKind::Unknown,
                };
                let codec = descriptions
                    .first()
                    .map(|d| d.codec.clone())
                    .unwrap_or_else(|| CodecKind::Unknown("Unknown".into()));
                MediaTrack {
                    id,
                    kind,
                    label: track_label(codec.short_name(), &number, init),
                    codec,
                    timescale: item.media_header.as_ref().map_or(0, |m| m.timescale.get()),
                    width: header.map(|h| u32::from(h.width_px())).filter(|&n| n > 0),
                    height: header.map(|h| u32::from(h.height_px())).filter(|&n| n > 0),
                    sample_rate: None,
                    channels: None,
                    decoder_config: None,
                    source_track_id: track_id,
                    init_packet: Some(init),
                    container_info: Some(TrackContainerInfo {
                        handler_fourcc: handler.map_or_else(
                            || "?".into(),
                            |h| FourCC::from(h.handler_type).to_string(),
                        ),
                        handler_name: handler.map(|h| h.name.clone()),
                        sample_entry_fourcc: descriptions.first().map(|d| format_fourcc(d.format)),
                        language: item
                            .media_header
                            .as_ref()
                            .and_then(|m| std::str::from_utf8(&m.language).ok().map(str::to_owned)),
                        declared_duration_ticks: item.media_header.as_ref().map(|m| m.duration),
                        alternate_group: header.map(|h| h.alternate_group),
                        stsd_byte_range: item.stsd_range.as_ref().map(absolute),
                        trak_byte_range: Some(absolute(&item.range)),
                        flags: None,
                        esds_object_type_indication: None,
                        declared_duration_ms: None,
                        declared_sample_count: None,
                        encrypted: descriptions
                            .iter()
                            .any(|d| d.status == Mp4DescriptionStatus::Encrypted),
                        capabilities: TrackCapabilities {
                            discovered: true,
                            demux_supported: false,
                            indexed: false,
                            syntax_inspectable: true,
                            preview_compatible: false,
                            reason: Some(TrackCapabilityReason::InvalidDecoderConfig {
                                code: "mp4.invalid_track".into(),
                            }),
                        },
                    }),
                }
            };
            // An init-only recording has no sample from which to derive
            // these facts. Retain transport policy separately from local
            // analysis and keep preview unavailable until media arrives.
            if let [desc] = descriptions.as_slice()
                && desc.local.is_some()
                && item.error.is_none()
                && let Some(info) = track.container_info.as_mut()
            {
                info.capabilities.demux_supported = true;
                info.capabilities.reason = (info.declared_sample_count == Some(0)).then(|| {
                    if movie.has_mvex() {
                        TrackCapabilityReason::NoMediaFragmentsYet
                    } else {
                        TrackCapabilityReason::EmptyTrack
                    }
                });
                if let Some(cfg) = desc.eac3_config() {
                    track.sample_rate = Some(cfg.streams()[0].sample_rate());
                    track.channels = Some(cfg.streams()[0].channels().into());
                }
            }
            super::alpha::restrict(&mut track, draft.container_configs.mp4.av2_alpha.get(&id));
            draft.tracks.push(track);
            draft
                .container_configs
                .mp4
                .descriptions
                .insert(id, Arc::from(descriptions));
            if let Some(error) = item.error {
                issue(
                    draft,
                    init,
                    None,
                    "MP4_INVALID_TRACK",
                    format!("Track {number}. {}", reason(&error)),
                );
                continue;
            }
            let (Some(track_id), Some(trak), Some(reader)) = (track_id, trak, reader) else {
                continue;
            };
            if duplicates.contains(&track_id) || track_id == 0 {
                issue(
                    draft,
                    init,
                    None,
                    "MP4_INVALID_TRACK_ID",
                    format!("Ambiguous track ID {track_id}"),
                );
                continue;
            }
            supported |= draft.container_configs.mp4.descriptions[&id]
                .iter()
                .any(|d| d.status == Mp4DescriptionStatus::Supported);
            self.indexer
                .tracks
                .insert((init, track_id), Track::new(id, avc_hevc_only));
            for entry in &trak.mdia.minf.stbl.stsd.entries {
                if let Ok(Some(info)) = mp4_adapter::cenc::CencTrackInfo::from_sample_entry(entry) {
                    let iv_size = info.per_sample_iv_size;
                    draft
                        .container_configs
                        .mp4
                        .cenc_tracks
                        .insert((init, track_id), info);
                    if let Some(senc) = &trak.mdia.minf.stbl.senc
                        && let Ok(entries) = senc.parse_entries(iv_size)
                    {
                        self.flat_senc.insert(track_id, entries.into());
                    }
                    break;
                }
            }
            super::edits::register_video_edit(draft, init, &movie, trak);
            if trak.mdia.hdlr.handler_type == HandlerType::Audio {
                super::edits::register_audio_edit(
                    draft,
                    init,
                    track_id,
                    reader.presentation_edit(),
                );
            }
            self.defaults.insert(track_id, reader.defaults().clone());
            let table = &trak.mdia.minf.stbl;
            // Keep the declared track and its counts, but do not schedule
            // samples or use the edit as a clock origin for other tracks.
            if reader.defaults().unsupported_essential_group.is_some() {
                if avc_hevc_only {
                    draft
                        .container_configs
                        .mp4
                        .note_uninterpreted_parameter_samples(table.stsz.sample_count().into());
                }
                continue;
            }
            if let Some((source, frame)) = reader.initial_configuration() {
                self.indexer.push(
                    draft,
                    bytes,
                    LocatedFrame {
                        init,
                        source,
                        discontinuity_sequence: epoch,
                        packets: vec![init],
                        frame,
                    },
                    None,
                    None,
                )?;
            }
            let mut groups = matches!(
                trak.mdia.hdlr.handler_type,
                HandlerType::Video | HandlerType::AuxiliaryVideo
            )
            .then(|| {
                let defaults = VisualGroupDefaults::new(table);
                let groups = defaults.samples(table);
                self.visual_groups.insert(track_id, defaults);
                groups
            });
            if let Some(kind) = groups.as_ref().and_then(|g| g.track_conflict()) {
                draft
                    .container_configs
                    .mp4
                    .visual_group_conflicts
                    .insert(id, kind);
            }
            let count = table.stsz.sample_count() as usize;
            let mut table_fault = groups.as_ref().and_then(|g| g.sap_error());
            if count > ((512 * 1024 * 1024) / size_of::<TrackSample>()).saturating_sub(flat.len()) {
                issue(
                    draft,
                    init,
                    None,
                    "MP4_SAMPLE_BUDGET",
                    format!("Track {track_id} exceeds the expanded sample budget"),
                );
            } else {
                match index_track_samples(trak, movie.mvhd.timescale) {
                    Ok(samples) => {
                        if !samples.is_empty() {
                            table_fault = None;
                        }
                        super::edits::bind_samples(draft, init, track_id, &samples);
                        flat.extend(samples.into_iter().enumerate().map(|(source_row, sample)| {
                            TrackSample {
                                track_id,
                                source_row,
                                sample,
                                flags_explicit: table.stss.is_some(),
                                after_gap: false,
                                visual_group: groups.as_mut().and_then(|g| g.next_sample()),
                                sap: groups.as_ref().and_then(|g| g.sample_sap()),
                            }
                        }));
                    }
                    Err(err) => issue(
                        draft,
                        init,
                        None,
                        "MP4_INVALID_TABLE",
                        format!("Track {track_id}. {}", reason(&err)),
                    ),
                }
            }
            // Table errors survive an empty or unusable sample index. For
            // indexed samples we bind the error to their physical records.
            if let Some(error) = table_fault {
                sap_issue(draft, init, None, track_id, error);
            }
            self.readers.insert(track_id, reader);
        }
        if !supported {
            issue(
                draft,
                init,
                None,
                "MP4_UNSUPPORTED_TRACKS",
                format!(
                    "None of the {} tracks in this initialization have a supported sample description.",
                    draft.tracks.len() - first_track
                ),
            );
        }
        if !movie.has_mvex()
            && let Some(duration) = declared_duration(&movie)
        {
            let ns = ticks_to_ns(i128::from(duration), movie.mvhd.timescale);
            draft.container_configs.mp4.declared_duration_ns = Some(ns as u128);
        }
        self.trex = movie.mvex.map(|m| m.trexs).unwrap_or_default();
        flat.sort_by_key(|s| s.sample.dts_ns);
        self.plan(&mut draft.container_configs.mp4, flat);
        Ok(())
    }

    fn plan(&mut self, records: &mut super::Mp4Records, mut samples: Vec<TrackSample>) {
        if !self.non_local.is_empty() || !self.opaque_parameter_slots.is_empty() {
            // Data in another resource has no range in this ByteSource.
            // Keep the declared count and the break in decode continuity.
            let mut gaps = HashSet::new();
            samples.retain_mut(|item| {
                // Only a resolved sample row selects a slot. The primary
                // track codec and unused stsd entries cannot establish loss.
                let slot = (item.track_id, item.sample.sample_description_index);
                if self.opaque_parameter_slots.contains(&slot) {
                    records.note_uninterpreted_parameter_samples(1);
                }
                if self.non_local.contains(&slot) {
                    gaps.insert(item.track_id);
                    return false;
                }
                item.after_gap |= gaps.remove(&item.track_id);
                true
            });
            self.trailing_gaps.extend(gaps);
        }
        if samples.is_empty() {
            return;
        }
        if self.shift.is_none() {
            let mut first = 0i128;
            let mut present = HashSet::new();
            for item in &samples {
                first = first.min(item.sample.dts_ns).min(item.sample.pts_ns);
                present.insert(item.track_id);
            }
            for (id, defaults) in &self.defaults {
                if defaults.unsupported_essential_group.is_none() && !present.contains(id) {
                    first = first.min(defaults.edit_shift_ns);
                }
            }
            self.shift = Some(-first);
        }
        // A later sample on the same track may be physically earlier. Do not
        // commit it until every predecessor can be resolved or proved missing.
        let mut through = HashMap::<u32, u64>::new();
        self.pending = samples
            .into_iter()
            .enumerate()
            .map(|(order, item)| {
                let offset = item.sample.file_offset;
                let bound = through.entry(item.track_id).or_default();
                if offset < *bound {
                    self.earlier.insert(offset, None);
                } else {
                    *bound = offset;
                }
                PendingSample {
                    ready_at: *bound,
                    order,
                    item,
                }
            })
            .collect();
        self.pending
            .sort_unstable_by_key(|s| std::cmp::Reverse(s.ready_at));
    }

    fn invalidate(&mut self, track_id: u32) {
        if let Some(reader) = self.readers.get_mut(&track_id) {
            reader.invalidate();
        }
        if let Some(init) = self.init
            && let Some(state) = self.indexer.tracks.get_mut(&(init, track_id))
        {
            state.break_timeline();
        }
    }

    fn invalidate_fragment(&mut self, init: PacketId) {
        for (id, reader) in &mut self.readers {
            reader.invalidate();
            if let Some(state) = self.indexer.tracks.get_mut(&(init, *id)) {
                state.break_timeline();
            }
        }
        for defaults in self.defaults.values_mut() {
            defaults.next_dts_ticks = None;
        }
    }

    /// Resolve each track in decode order. At a real boundary an unresolved
    /// predecessor is a gap, even when its offset is beyond the entire file.
    fn release(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        current: Option<MediaExtent>,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<()> {
        let Some(init) = self.init else { return Ok(()) };
        let mut ready = if let Some(extent) = current {
            for (_, source) in self.earlier.range_mut(extent.payload..extent.end) {
                *source = Some(extent);
            }
            let first = self.pending.partition_point(|s| s.ready_at >= extent.end);
            self.pending.split_off(first)
        } else {
            std::mem::take(&mut self.pending)
        };
        ready.sort_unstable_by_key(|s| s.order);
        let mut missing = 0;
        let mut first_missing = None;
        let mut missing_group_fault = None;
        for (index, queued) in ready.into_iter().enumerate() {
            if index.is_multiple_of(128) {
                observer.checkpoint(IndexPhase::Reading {
                    offset: current.map_or(bytes.len(), |e| {
                        draft.packets[e.packet.0 as usize].byte_range.start
                    }),
                    bytes: bytes.len(),
                })?;
            }
            let item = queued.item;
            let source = current.filter(|e| e.contains(&item)).or_else(|| {
                self.earlier
                    .get(&item.sample.file_offset)
                    .copied()
                    .flatten()
                    .filter(|e| e.contains(&item))
            });
            let Some(source) = source else {
                missing += 1;
                // A sample outside mdat has no frame ID. Retain the first
                // independent mapping error with the missing extent batch.
                if missing_group_fault.is_none()
                    && let Some(groups) = &item.sap
                    && let Some(track) = self.indexer.tracks.get(&(init, item.track_id))
                    && let Some(index) = item.sample.sample_description_index.checked_sub(1)
                    && draft
                        .container_configs
                        .mp4
                        .descriptions
                        .get(&track.id)
                        .and_then(|descriptions| descriptions.get(index as usize))
                        .is_some_and(|d| d.codec == crate::codecs::AV2)
                    && let Err(error) = groups.validate_av2(None)
                {
                    missing_group_fault = Some((item.track_id, error));
                }
                self.next_encryption(item.track_id);
                self.invalidate(item.track_id);
                first_missing.get_or_insert(item);
                continue;
            };
            if item.after_gap {
                self.invalidate(item.track_id);
            }
            let span = SourceSpan {
                offset: item.sample.file_offset - source.start,
                size: item.sample.size,
            };
            // Keep the original syntax row across DTS sorting, deferred mdat
            // resolution and any configuration records inserted by publish.
            let source_row = item.source_row;
            let frame = self.publish(draft, bytes, init, source.packet, item, span)?;
            if let Some(moof) = self.fragment {
                draft
                    .container_configs
                    .mp4
                    .publish_duration(moof, source_row, frame);
            }
        }
        if let Some((track, error)) = missing_group_fault {
            sap_issue(draft, self.fragment.unwrap_or(init), None, track, error);
        }
        if let Some(first) = first_missing {
            issue(
                draft,
                current.map(|e| e.packet).or(self.fragment).unwrap_or(init),
                None,
                "MP4_SAMPLE_RANGE",
                format!(
                    "{} sample(s) lack a complete mdat extent. First track {}, offset {}, size {}.",
                    missing, first.track_id, first.sample.file_offset, first.sample.size
                ),
            );
        }
        Ok(())
    }

    /// Complete a fragment without manufacturing samples for missing bytes.
    pub fn finish(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<bool> {
        let changed = !self.pending.is_empty();
        if changed {
            self.release(draft, bytes, None, observer)?;
        }
        self.earlier.clear();
        for track in std::mem::take(&mut self.trailing_gaps) {
            self.invalidate(track);
        }
        self.fragment = None;
        Ok(changed)
    }

    /// Process the exact captured box. Logical offsets are those of this
    /// demux stream, which may be interleaved in the capture byte source.
    pub fn index_box(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        packet: PacketId,
        position: Option<Mp4BoxPosition>,
        observer: &mut dyn IndexObserver,
    ) -> AnalyzerResult<()> {
        let range = draft.packets[packet.0 as usize].byte_range.clone();
        // Even an mdat spanning many HTTP chunks needs only a box
        // header here. Each actual sample is sliced independently.
        let prefix = bytes.slice_bytes(range.start..range.start + range.len().min(32))?;
        let header = match BoxHeader::decode_prefix(prefix) {
            Ok((header, _)) if header.total_size().is_none_or(|n| n == range.len() as u64) => {
                header
            }
            Ok(_) => {
                issue(
                    draft,
                    packet,
                    None,
                    "MP4_BOX_RANGE",
                    "Incomplete top-level box".into(),
                );
                return Ok(());
            }
            Err(e) => {
                issue(draft, packet, None, "MP4_BOX_RANGE", reason(&e));
                return Ok(());
            }
        };
        let stream = *self.stream.get_or_insert(packet);
        let file_box = position.is_none();
        let position = position.unwrap_or(Mp4BoxPosition {
            stream,
            init: if header.box_type == FourCC::MOOV {
                Some(packet)
            } else {
                self.init
            },
            epoch: None,
            offset: range.start as u64,
        });
        draft
            .container_configs
            .mp4
            .positions
            .insert(packet, position);
        let Mp4BoxPosition { offset, epoch, .. } = position;
        // An old media callback may arrive after a new moov reused all
        // numeric track IDs. Keep its packet, never mutate the new cursor.
        if matches!(header.box_type, FourCC::MOOF | FourCC::MDAT)
            && (position.init != self.init
                || position.stream != stream
                || (header.box_type == FourCC::MDAT
                    && self.fragment.is_some()
                    && epoch != self.epoch))
        {
            issue(
                draft,
                packet,
                None,
                "MP4_STALE_INIT",
                "Media belongs to a different initialization, stream or continuity epoch".into(),
            );
            return Ok(());
        }
        let payload = || bytes.slice_bytes(range.start + header.header_size as usize..range.end);
        match header.box_type {
            FourCC::FTYP => {
                self.pending_ftyp =
                    Some((packet, range.start + header.header_size as usize..range.end));
            }
            FourCC::MOOV => {
                self.finish(draft, bytes, observer)?;
                self.open(draft, bytes, packet, payload()?, epoch)?;
            }
            FourCC::MOOF => {
                self.finish(draft, bytes, observer)?;
                let Some(init) = self.init else {
                    issue(
                        draft,
                        packet,
                        None,
                        "MP4_MISSING_INIT",
                        "No initialization for this fragment".into(),
                    );
                    return Ok(());
                };
                // HLS may provide the first sequence only on the media
                // resource. Binding it to the init is not a discontinuity.
                if self.epoch.is_some() && self.epoch != epoch {
                    self.shift = None;
                    self.invalidate_fragment(init);
                }
                self.epoch = epoch;
                self.fragment = Some(packet);
                self.frag_senc.clear();
                let durations = &mut draft.container_configs.mp4.durations;
                match index_fragment_with_visual_groups(
                    payload()?,
                    offset,
                    &mut self.defaults,
                    &self.trex,
                    &self.visual_groups,
                    |binding, layout| durations.observe(init, packet, binding, layout),
                ) {
                    Ok((index, moof)) => {
                        for (source, kind) in index.visual_group_conflicts {
                            if let Some(track) = self.indexer.tracks.get(&(init, source)) {
                                draft
                                    .container_configs
                                    .mp4
                                    .visual_group_conflicts
                                    .insert(track.id, kind);
                            }
                        }
                        for traf in moof.trafs {
                            let source = traf.tfhd.track_id;
                            if traf.truns.iter().all(|run| run.sample_count == 0)
                                && let Some(defaults) = self.visual_groups.get(&source)
                                && let Some(error) = defaults.fragment(&traf).sap_error()
                            {
                                sap_issue(draft, packet, None, source, error);
                            }
                            if let Some(senc) = traf.senc {
                                let iv_size = draft
                                    .container_configs
                                    .mp4
                                    .cenc_tracks
                                    .get(&(init, traf.tfhd.track_id))
                                    .map_or(8, |c| c.per_sample_iv_size);
                                if let Ok(entries) = senc.parse_entries(iv_size) {
                                    self.frag_senc.insert(traf.tfhd.track_id, entries.into());
                                }
                            }
                        }
                        for (source, count) in index.declared_counts {
                            if let Some(track) = self.indexer.tracks.get(&(init, source))
                                && let Some(info) =
                                    draft.tracks[track.id.0 as usize].container_info.as_mut()
                            {
                                let total = info.declared_sample_count.get_or_insert(0);
                                *total = total.saturating_add(count);
                                if let Some(grouping_type) = self
                                    .defaults
                                    .get(&source)
                                    .and_then(|track| track.unsupported_essential_group)
                                {
                                    // Excluded trafs contribute no layout rows. Charge
                                    // each declaration once, including later fragments
                                    // after the first diagnostic for this track.
                                    if track.avc_hevc_only {
                                        draft
                                            .container_configs
                                            .mp4
                                            .note_uninterpreted_parameter_samples(count);
                                    }
                                    if matches!(
                                        info.capabilities.reason,
                                        Some(
                                            TrackCapabilityReason::UnsupportedEssentialGroup { .. }
                                        )
                                    ) {
                                        continue;
                                    }
                                    info.capabilities.demux_supported = false;
                                    info.capabilities.preview_compatible = false;
                                    info.capabilities.reason =
                                        Some(TrackCapabilityReason::UnsupportedEssentialGroup {
                                            grouping_type: grouping_type.to_string(),
                                        });
                                    issue(
                                        draft,
                                        packet,
                                        None,
                                        "MP4_UNSUPPORTED_ESSENTIAL_GROUP",
                                        format!(
                                            "Track {source} requires essential sample group {grouping_type}"
                                        ),
                                    );
                                    continue;
                                }
                                if count != 0
                                    && matches!(
                                        info.capabilities.reason,
                                        Some(
                                            TrackCapabilityReason::EmptyTrack
                                                | TrackCapabilityReason::NoMediaFragmentsYet
                                        )
                                    )
                                {
                                    info.capabilities.reason = None;
                                }
                            }
                        }
                        for fault in index.issues {
                            issue(
                                draft,
                                packet,
                                None,
                                "MP4_INVALID_FRAGMENT",
                                fault.to_string(),
                            );
                        }
                        self.trailing_gaps = index.trailing_gaps;
                        self.plan(&mut draft.container_configs.mp4, index.samples);
                    }
                    Err(e @ Mp4AdapterError::Format(_)) if file_box => {
                        return Err(e).diagnose(crate::AnalyzerError::Container);
                    }
                    Err(e) => {
                        self.invalidate_fragment(init);
                        issue(draft, packet, None, "MP4_INVALID_FRAGMENT", reason(&e));
                    }
                }
            }
            FourCC::MDAT => {
                let Some(end) = offset.checked_add(range.len() as u64) else {
                    issue(
                        draft,
                        packet,
                        None,
                        "MP4_BOX_RANGE",
                        "Overflowing mdat extent".into(),
                    );
                    return Ok(());
                };
                let extent = MediaExtent {
                    packet,
                    start: offset,
                    payload: offset + header.header_size,
                    end,
                };
                self.release(draft, bytes, Some(extent), observer)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn next_encryption(
        &mut self,
        track_id: u32,
    ) -> Option<mp4_formats::boxes::cenc::SampleEncryptionEntry> {
        let entries = if self.fragment.is_some() {
            &mut self.frag_senc
        } else {
            &mut self.flat_senc
        };
        entries.get_mut(&track_id)?.pop_front()
    }

    fn publish(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        init: PacketId,
        packet: PacketId,
        item: TrackSample,
        span: SourceSpan,
    ) -> AnalyzerResult<FrameId> {
        let track_id = item.track_id;
        let senc_entry = self.next_encryption(track_id);
        let mut sample = item.sample;
        let edit = (sample.dts_ns, sample.pts_ns);
        let shift = self.shift.unwrap_or_default();
        sample.dts_ns += shift;
        sample.pts_ns += shift;
        let range = span_in(&draft.packets[packet.0 as usize], span)?;
        let raw = bytes.slice_bytes(range.clone())?;
        let packets: Vec<_> = self.fragment.into_iter().chain([packet]).collect();
        let reader = self.readers.get_mut(&track_id).expect("resolved track");
        let track = self
            .indexer
            .tracks
            .get_mut(&(init, track_id))
            .expect("resolved track");
        let id = track.id;
        let desc = sample
            .sample_description_index
            .checked_sub(1)
            .and_then(|slot| draft.container_configs.mp4.descriptions[&id].get(slot as usize));
        if draft
            .container_configs
            .video_assembly
            .requires_av2_history()
            && desc.is_some_and(|d| d.codec != crate::codecs::AV2)
        {
            track.non_av2_samples += 1;
        }
        let status = desc.map_or(Mp4DescriptionStatus::Invalid, |d| d.status);
        let sync = SampleSync::from(&item);
        let color = desc.and_then(|d| d.color);
        let mut failure = None;
        // A local fallback may retain diagnostic samples. Only the shared
        // interpreter can commit the generation used by the delivery tap.
        if desc.is_some_and(|d| d.status == Mp4DescriptionStatus::Supported && !d.file_only()) {
            match reader.interpret(raw.clone(), sample, span, shift) {
                Ok(parsed) => {
                    if let Some((source, frame)) = parsed.configuration {
                        self.indexer.push(
                            draft,
                            bytes,
                            LocatedFrame {
                                init,
                                source,
                                discontinuity_sequence: self.epoch,
                                frame,
                                packets: packets.clone(),
                            },
                            None,
                            None,
                        )?;
                    }
                    let frame_id = self.indexer.push(
                        draft,
                        bytes,
                        LocatedFrame {
                            init,
                            source: parsed.source,
                            discontinuity_sequence: self.epoch,
                            frame: parsed.frame,
                            packets,
                        },
                        Some(&item),
                        parsed.parameters,
                    )?;
                    check_sample(draft, reader, packet, frame_id, item);
                    return Ok(frame_id);
                }
                Err(e) => failure = Some(e),
            }
        }
        let codec = desc
            .map(|d| d.codec.clone())
            .unwrap_or_else(|| CodecKind::Unknown("Unknown".into()));
        let local = desc.and_then(|d| d.local.clone());
        let missing = desc.is_none();
        if !matches!(local, Some(description::Local::Av2(_))) {
            reader.invalidate();
        }
        let state = self
            .indexer
            .tracks
            .get_mut(&(init, track_id))
            .expect("resolved track");
        let index = draft.frames.len();
        let frame_id = FrameId(index as u32);
        let config = state.config.filter(|(_, c)| {
            draft
                .container_configs
                .mp4
                .frames
                .get(c)
                .is_some_and(|r| r.source.description_index == sample.sample_description_index)
        });
        let previous_av2 = if state.config.is_some() && config.is_none() {
            // Do not revive a file-local binding after an opaque stsd slot.
            let previous = state.av2.take();
            state.invalidate();
            previous
        } else {
            if local.is_none() {
                state.video.invalidate();
            }
            None
        };
        let record = Mp4Record {
            init,
            duration_omitted: false,
            sync: Some(sync),
            status,
            edited_ns: Some(edit),
            delivered: false,
            gap_before: false,
            inspection_only: failure.is_some(),
            discontinuity_sequence: self.epoch,
            source: SampleSource {
                track_id,
                description_index: sample.sample_description_index,
                generation: config.map_or(0, |(g, _)| g),
                payload: SamplePayload::Data {
                    span,
                    clock: sample.clock,
                },
            },
            config: config.map(|(_, c)| c),
            dts_ns: sample.dts_ns.clamp(0, u64::MAX.into()) as u64,
            pts_ns: sample.pts_ns.clamp(0, u64::MAX.into()) as u64,
            av2_direct_layer: None,
            audible_samples: None,
            presentation: None,
        };
        if let Some(local) = local {
            let track = &mut draft.tracks[id.0 as usize];
            if let Some(info) = &mut track.container_info {
                info.capabilities.demux_supported = true;
                info.capabilities.syntax_inspectable = true;
            }
            return match local {
                description::Local::Av2(desc) => {
                    let location = reader.record(sample.sample_description_index).ok_or(
                        crate::AnalyzerError::InvalidSampleSource {
                            track_id,
                            init: init.0,
                        },
                    )?;
                    let frame_id = state.index_av2(
                        draft,
                        record,
                        Captured {
                            raw,
                            range,
                            packets,
                            codec,
                            kind: FrameKind::Unit,
                            damaged: false,
                        },
                        (location, &desc, color),
                        previous_av2,
                        (reader, sample, span, &item),
                    )?;
                    check_sample(draft, reader, packet, frame_id, item);
                    Ok(frame_id)
                }
                description::Local::ProRes => {
                    let frame_id = state.index_record(
                        draft,
                        record,
                        Captured {
                            raw,
                            range,
                            packets,
                            codec,
                            kind: FrameKind::VideoKey,
                            damaged: false,
                        },
                    );
                    check_sample(draft, reader, packet, frame_id, item);
                    Ok(frame_id)
                }
                description::Local::Eac3(config) => {
                    let location = reader.record(sample.sample_description_index).ok_or(
                        crate::AnalyzerError::InvalidSampleSource {
                            track_id,
                            init: init.0,
                        },
                    )?;
                    state.index_rejected_eac3(
                        draft,
                        bytes,
                        record,
                        Captured {
                            raw,
                            range,
                            packets,
                            codec,
                            kind: FrameKind::Audio,
                            damaged: false,
                        },
                        (location, &config),
                        failure
                            .as_ref()
                            .expect("E-AC-3 uses the shared interpreter"),
                    )
                }
            };
        }
        let is_corrupted = failure.is_some() || status == Mp4DescriptionStatus::Invalid;
        let label = if is_corrupted {
            "Damaged"
        } else if status == Mp4DescriptionStatus::Encrypted {
            "Encrypted"
        } else {
            "Unsupported"
        };
        let mut frame = MediaFrame {
            id: frame_id,
            index,
            track_id: id,
            codec,
            kind: FrameKind::Unit,
            dts_ms: (record.dts_ns / 1_000_000) as i64,
            pts_ms: (record.pts_ns / 1_000_000) as i64,
            cts_ms: ((edit.1 - edit.0) / 1_000_000) as i64,
            duration_ms: record.duration_us().map(|v| (v / 1000) as i64),
            byte_range: range.clone(),
            payload_range: range,
            gop_index: state.gop,
            sub_units: Vec::new(),
            packet_ids: packets,
            is_corrupted,
            is_error_propagated: false,
            summary: format!("{label} sample · Track {track_id} · {}B", sample.size),
        };
        if failure.is_some() {
            // A failed codec admission can still yield addressable syntax.
            // Keep these ranges without committing an update or promoting
            // the sample to a playable picture.
            super::index_units(
                &mut frame,
                &mut draft.sub_units,
                &record,
                &mut crate::video::Track::default(),
                &mut draft.container_configs,
                raw,
            );
            frame.kind = FrameKind::Unit;
            frame.is_corrupted = true;
        }
        for p in &frame.packet_ids {
            let p = &mut draft.packets[p.0 as usize];
            if p.frame_id.is_none() {
                p.frame_id = Some(frame_id);
            } else {
                p.extra_frame_ids.push(frame_id);
            }
        }
        draft.container_configs.project = Some(super::metadata);
        if status == Mp4DescriptionStatus::Encrypted
            && let Some(entry) = senc_entry
        {
            draft
                .container_configs
                .mp4
                .cenc_samples
                .insert(frame_id, entry);
        }
        super::edits::index_timing(draft, &record, &mut frame);
        draft.container_configs.mp4.insert(frame_id, record, None);
        draft.frames.push(frame);
        if draft.frames[index].codec == crate::codecs::AV2
            && let Some(groups) = &item.sap
            && let Err(error) = groups.validate_av2(None)
        {
            sap_issue(draft, packet, Some(frame_id), track_id, error);
        }
        if let Some(error) = failure {
            issue(
                draft,
                packet,
                Some(frame_id),
                "MP4_INVALID_SAMPLE",
                format!(
                    "Track {track_id}, offset {}. {}",
                    sample.file_offset,
                    reason(&error)
                ),
            );
        } else if missing {
            issue(
                draft,
                packet,
                Some(frame_id),
                "MP4_INVALID_DESCRIPTION",
                format!(
                    "Track {track_id} has no stsd #{}",
                    sample.sample_description_index
                ),
            );
        }
        Ok(frame_id)
    }
}

fn check_sample(
    draft: &mut IngestDraft,
    reader: &mut SampleInterpreter,
    packet: PacketId,
    frame_id: FrameId,
    item: TrackSample,
) {
    let track_id = item.track_id;
    let file_offset = item.sample.file_offset;
    let frame = &draft.frames[frame_id.0 as usize];
    if frame.codec == crate::codecs::AV2
        && let Some(groups) = item.sap
    {
        draft
            .container_configs
            .mp4
            .sap_groups
            .insert((frame.track_id, frame_id), groups);
    }
    if let Some(groups) = item.visual_group {
        draft
            .container_configs
            .mp4
            .visual_groups
            .insert((frame.track_id, frame_id), groups);
    }
    if frame.is_corrupted {
        reader.invalidate();
        issue(
            draft,
            packet,
            Some(frame_id),
            "MP4_INVALID_SAMPLE",
            format!("Track {track_id}, sample at {}", file_offset),
        );
    } else if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        && item.sample.is_sync != (frame.kind == FrameKind::VideoKey)
        && (frame.codec != crate::codecs::AV2 || super::av2::known_access(draft, frame_id))
    {
        issue(
            draft,
            packet,
            Some(frame_id),
            "MP4_SYNC_CONFLICT",
            format!(
                "Track {track_id}, sync declaration {} disagrees with the sample at {}",
                item.sample.is_sync, file_offset
            ),
        );
    }
}

pub(super) fn index_file(
    draft: &mut IngestDraft,
    bytes: &ByteSource,
    boxes: &[Mp4BoxLocation],
    first_init: Option<PacketId>,
    observer: &mut dyn IndexObserver,
) -> AnalyzerResult<()> {
    // The first physical box identifies the stream, even when we need
    // a trailing moov to interpret the samples in an earlier mdat.
    let require_history = draft
        .container_configs
        .video_assembly
        .requires_av2_history();
    let multiple_inits = boxes.iter().filter(|b| b.box_type == FourCC::MOOV).count() > 1;
    if require_history && (multiple_inits || first_init.is_none()) {
        return Err(crate::AnalyzerError::InvalidRange(
            "An AV2 operating point or complete stream requires exactly one movie initialization"
                .into(),
        ));
    }
    let stream = PacketId(0);
    let mut input = Mp4Stream {
        stream: Some(stream),
        ..Default::default()
    };
    if let Some(init) = first_init {
        if let Some(i) = boxes[..init.0 as usize]
            .iter()
            .rposition(|b| b.box_type == FourCC::FTYP)
        {
            let loc = &boxes[i];
            input.pending_ftyp = Some((
                PacketId(i as u32),
                loc.payload_start as usize..loc.end as usize,
            ));
        }
        input.index_box(draft, bytes, init, None, observer)?;
    }
    let first_orphan = first_init.and_then(|init| {
        boxes[..init.0 as usize]
            .iter()
            .position(|b| b.box_type == FourCC::MOOF)
    });
    if let Some(i) = first_orphan {
        if require_history {
            return Err(crate::AnalyzerError::InvalidRange(
                "An AV2 movie fragment precedes its initialization".into(),
            ));
        }
        issue(
            draft,
            PacketId(i as u32),
            None,
            "MP4_MISSING_INIT",
            "Fragment precedes its initialization".into(),
        );
    }
    for (i, loc) in boxes.iter().enumerate() {
        let packet = PacketId(i as u32);
        if Some(packet) == first_init {
            continue;
        }
        // A trailing moov can describe a flat mdat, never an earlier fragment.
        if first_init.is_some_and(|id| {
            packet > id
                || (loc.box_type == FourCC::MDAT && first_orphan.is_none_or(|orphan| i < orphan))
        }) && matches!(
            loc.box_type,
            FourCC::FTYP | FourCC::MOOV | FourCC::MOOF | FourCC::MDAT
        ) {
            input.index_box(draft, bytes, packet, None, observer)?;
        } else {
            // The scan already established the extent. Do not give a
            // leading ftyp (or a standalone segment) a future init.
            let position = Mp4BoxPosition {
                stream,
                init: first_init.filter(|id| *id < packet).and(input.init),
                epoch: None,
                offset: loc.start,
            };
            draft
                .container_configs
                .mp4
                .positions
                .insert(packet, position);
        }
    }
    input.finish(draft, bytes, observer)?;
    if require_history {
        super::av2::finish_file(draft, input.indexer)?;
    }
    if boxes.iter().any(|b| b.box_type == FourCC::MOOF) || multiple_inits {
        draft.container_configs.mp4.declared_duration_ns = None;
    }
    Ok(())
}
