//! Copy a sample range to a seekable movie. Box offsets, sample tables and
//! track edits are owned by the same muxer that writes client recordings.

mod alpha;

use crate::{Movie, MovieInventory, Mp4VideoEdit, TrackCapabilityReason};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    io::{Seek, Write},
    num::NonZeroU64,
};
use yams_diagnostics::ResultExt;

use codec_common::audio::{AudioConfig, AudioPresentation};
use media_core::MediaFrame as Encoded;
use mp4_adapter::{
    demux::Av2AnnexBExtractor,
    mux::{
        Av2AlphaEntry, Av2FileRemuxEntry, Av2FileValidator, Av2PairSample, Av2PairValidator,
        Av2RemuxClock, Av2RemuxEntry, Mp4Muxer, RemuxAudioStart, RemuxSample, VideoClipTiming,
        VideoPresentation,
    },
};
use mp4_formats::fourcc::FourCC;

use super::{ExportPlan, ExportRange, av2::Projection, plan::Layout};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, CodecKind, FrameId, FrameKind, MediaFrame,
    SnapshotVec, TrackId, TrackKind,
    ingest::mp4::{Mp4Av2Alpha, Mp4Description, Mp4Record, video_edit_plan},
};

fn missing() -> AnalyzerError {
    AnalyzerError::InvalidRange("MP4 sample has no source clock or effective configuration".into())
}

use super::{ExportTarget, ExportTracks, PreparedExport};

fn group_error(id: FrameId, group: FourCC) -> AnalyzerError {
    AnalyzerError::InvalidRange(format!(
        "AV2 sample #{} requires visual sample group {group}",
        id.0
    ))
}

fn check_av2_essential_group(session: &AnalysisSession, track: TrackId) -> AnalyzerResult<()> {
    // A later fragment can introduce an essential group and stop sample
    // indexing for this track. Its missing suffix has no FrameId to look up.
    if let Some(TrackCapabilityReason::UnsupportedEssentialGroup { grouping_type }) = session
        .track(track)
        .and_then(|t| t.container_info.as_ref())
        .and_then(|info| info.capabilities.reason.as_ref())
    {
        return Err(AnalyzerError::InvalidRange(format!(
            "AV2 track #{} requires essential sample group {grouping_type}",
            track.0
        )));
    }
    Ok(())
}

fn check_av2_range(
    session: &AnalysisSession,
    track: TrackId,
    first: FrameId,
    last: FrameId,
) -> AnalyzerResult<Option<(FrameId, FourCC)>> {
    check_av2_essential_group(session, track)?;
    let required = session.mp4_required_visual_group(track, first, last);
    if let Some((id, group)) = required
        && session.mp4_visual_group_conflict(track).is_some()
    {
        return Err(group_error(id, group));
    }
    Ok(required)
}

enum Av2Layout {
    Single,
    Grouped,
    Pair,
}

fn check_av2_start(session: &AnalysisSession, id: FrameId) -> AnalyzerResult<()> {
    if session.frame(id).ok_or_else(missing)?.kind != FrameKind::VideoKey {
        return Err(AnalyzerError::InvalidRange(format!(
            "AV2 sample #{} must start at a closed random access point",
            id.0
        )));
    }
    Ok(())
}

fn av2_entry(session: &AnalysisSession, id: FrameId) -> AnalyzerResult<(FrameId, &Mp4Description)> {
    let declaration = session.mp4_av2_declaration(id).ok_or_else(missing)?;
    let origin = session.frame(declaration).ok_or_else(missing)?;
    let frame = session.frame(id).ok_or_else(missing)?;
    let desc = session
        .mp4_description(id)
        .filter(|d| {
            d.av2_config().is_some()
                && d.record.as_ref() == Some(&origin.payload_range)
                && origin.track_id == frame.track_id
        })
        .ok_or_else(missing)?;
    Ok((declaration, desc))
}

// A local transport projection does not establish one fixed X for a
// range. Two individually representable keys may name different streams.
// Use original samples throughout such a cut, including its first key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Av2Evidence {
    Transport,
    Partial,
    Multistream,
}

impl Av2Evidence {
    fn select(
        session: &AnalysisSession,
        runs: impl Iterator<Item = FrameId>,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<Self> {
        let mut evidence = Self::Transport;
        let mut layer = None;
        for id in runs {
            checkpoint()?;
            let Some(frame) = session.mp4_config(id) else {
                evidence = Self::Partial;
                continue;
            };
            let Encoded::VideoConfig { config, .. } = frame else {
                return Err(missing());
            };
            let codec_common::video::VideoConfig::Av2(av2) = config.as_ref() else {
                return Err(missing());
            };
            let x = av2.sequence().header().xlayer_id();
            if layer.replace(x).is_some_and(|prior| prior != x) {
                return Ok(Self::Multistream);
            }
        }
        Ok(evidence)
    }

    fn config(self, session: &AnalysisSession, id: FrameId) -> Option<&Encoded> {
        match self {
            Self::Transport | Self::Partial => session.mp4_config(id),
            Self::Multistream => None,
        }
    }
}

/// One physical sample description per elementary stream (AV2-ISOBMFF §3.4.1).
/// A sample may activate a new in-band header without changing this entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Av2StreamPlan {
    evidence: Av2Evidence,
    track: TrackId,
    first: FrameId,
    point: Option<crate::Av2OperatingPoint>,
}

impl Av2StreamPlan {
    pub(super) fn emit(
        &self,
        session: &AnalysisSession,
        range: ExportRange,
        output: &mut dyn Write,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<usize> {
        let (declaration, desc) = av2_entry(session, self.first)?;
        let mut extractor =
            Av2AnnexBExtractor::decode_exact(session.source.slice_bytes(desc.range.clone())?)
                .diagnose(AnalyzerError::Container)?;
        let mut written = 0usize;
        let mut position = 0usize;
        let mut projection = self.point.map(Projection::new);
        for frame in session.frames.range(range.start_frame..=range.end_frame) {
            checkpoint()?;
            if frame.track_id != self.track || frame.kind == FrameKind::Config {
                continue;
            }
            if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                || session.mp4_av2_declaration(frame.id) != Some(declaration)
            {
                return Err(AnalyzerError::InvalidRange(format!(
                    "AV2 Annex B requires consecutive samples of one sample entry (record #{})",
                    frame.id.0
                )));
            }
            let offset = frame.payload_range.start as u64;
            let clock = session
                .mp4_record(frame.id)
                .and_then(|record| record.clock())
                .ok_or_else(missing)?;
            let payload = session.source.slice_bytes(frame.payload_range.clone())?;
            // A file may carry several coded layers in a single sample.
            // Only the transport representation has one active configuration.
            let bytes = match self.evidence.config(session, frame.id) {
                Some(config) => extractor.extract_sample(config, offset, clock, payload),
                None => extractor.extract_file_sample(offset, clock, payload),
            }
            .diagnose(AnalyzerError::Container)?;
            let len = if let Some(projection) = &mut projection {
                // §3.4.1 restores the external bank, CI and each TD before
                // Annex F selection. Never apply file offsets to these bytes.
                let unit = projection.sample(position, bytes.clone())?;
                check_projection(session, frame.id, &unit)?;
                for obu in unit.obus() {
                    let physical = obu.range();
                    output.write_all(&bytes[physical.start - position..physical.end - position])?;
                }
                position += bytes.len(); // checked by the extractor
                unit.encoded_len()
            } else {
                output.write_all(&bytes)?;
                bytes.len()
            };
            written = written.checked_add(len).ok_or_else(|| {
                AnalyzerError::InvalidRange("AV2 output exceeds platform limits".into())
            })?;
        }
        if let Some(projection) = projection {
            projection.finish()?;
        }
        Ok(written)
    }
}

// The extractor validates physical sample properties and metadata on the
// full TU. Check the retained instructions against the original point view,
// including the opacity obligation of the actual composition instruction.
fn check_projection(
    session: &AnalysisSession,
    id: FrameId,
    unit: &codec_av2::assembly::Av2TemporalUnit,
) -> AnalyzerResult<()> {
    use crate::ingest::{
        av2_container_color,
        elementary::{FrameSyntax, assemblies, av2_frame_color},
        mp4::Mp4Av2Plane,
    };
    let changed = || {
        AnalyzerError::InvalidRange(format!(
            "AV2 standalone projection changes the selected picture at sample #{}",
            id.0,
        ))
    };
    let mut expected = assemblies(session).ok_or_else(changed)?.for_record(id);
    for frame in unit.frames() {
        let source = expected.next().ok_or_else(changed)?;
        let FrameSyntax::Av2 {
            header,
            output,
            order_hint,
            existing_slot,
            color,
            ..
        } = source.syntax
        else {
            return Err(changed());
        };
        let info = frame.info();
        if header != frame.header()
            || output != frame.output()
            || order_hint != info.order_hint.or(info.sef_order_hint)
            || existing_slot != info.frame_to_show_map_idx
            || source.display_size != frame.display_size()
        {
            return Err(changed());
        }
        // Direct nclx (including unspecified defaults) and its reconstructed
        // CI are checked by the adapter. Other M/X layers use LCR and OPS.
        if av2_container_color(session, source).is_none() && color != av2_frame_color(frame, unit) {
            return Err(changed());
        }
    }
    if expected.next().is_some() {
        return Err(changed());
    }
    if let Some(link) = session.mp4_av2_embedded_alpha(id) {
        let graph = session.presentation();
        let colour = link.colour.iter().find_map(|&id| graph.action_for_unit(id));
        let aligned = match colour {
            Some(action) => graph.instruction_display(action.id).is_some_and(|event| {
                matches!(session.mp4_av2_plane(event.id), Mp4Av2Plane::Colour { .. })
            }),
            // A sparse sample may have no pictures of this pair. An
            // isolated opacity instruction cannot stand in for the pair.
            None => !link
                .opacity
                .iter()
                .any(|&id| graph.action_for_unit(id).is_some()),
        };
        if !aligned {
            return Err(AnalyzerError::InvalidRange(format!(
                "AV2 sample #{} requires unambiguous embedded opacity",
                id.0
            )));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MoviePlan {
    tracks: ExportTracks,
    video_edit: Option<VideoPresentation>,
    // The selected video track has one immutable stsd inventory. Several
    // in-band configurations may use the same physical slot.
    av2: Option<Av2Plan>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Av2Plan {
    Single(BTreeMap<u32, Av2RemuxEntry>),
    Pair {
        colour: BTreeMap<u32, Av2RemuxEntry>,
        alpha: BTreeMap<u32, Av2AlphaEntry>,
    },
    File {
        entries: BTreeMap<u32, Av2FileRemuxEntry>,
        evidence: Av2Evidence,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditImpact {
    Intact,
    Retimed,
    Excluded,
    Trimmed,
    Unsupported(&'static str),
}

/// Samples exclude configuration records. Description changes and damaged
/// spans are indexed separately from the original transport order.
#[derive(Debug, Clone, Default)]
pub(super) struct TrackIndex {
    samples: SnapshotVec<(FrameId, usize)>,
    invalid: SnapshotVec<FrameId>,
    cuts: SnapshotVec<FrameId>,
    // An AV2 clip must start on a key. Only the first uncertain sample
    // per GOP is needed to trigger an exact preflight for any such cut.
    av2_clock_checks: SnapshotVec<FrameId>,
    av2_unchecked_start: Option<u64>,
    // A long empty edit can exclude thousands of samples. Keep only state
    // changes, including the transition back to a fully visible sample.
    edits: SnapshotVec<(FrameId, EditImpact)>,
    av2_runs: SnapshotVec<(FrameId, FrameId)>,
    // Within each GOP only record the samples that extend the required
    // in-band prefix. A cut can never start half-way through a GOP.
    av2_preroll: SnapshotVec<(FrameId, FrameId)>,
    av2_floor: Option<FrameId>,
    previous: Option<(u64, Option<u64>, CodecKind)>,
}

impl TrackIndex {
    pub(super) fn push(
        &mut self,
        frame: &MediaFrame,
        draft: &crate::ingest::IngestDraft,
        graph: &crate::presentation::PresentationIndex,
        source_len: usize,
    ) {
        let record = draft.container_configs.mp4.frames.get(&frame.id);
        let bytes = self.samples.last().map_or(0, |v| v.1);
        let total = bytes.checked_add(frame.payload_range.len());
        self.samples.push((frame.id, total.unwrap_or(usize::MAX)));
        if total.is_none()
            || frame.is_corrupted
            || frame.is_error_propagated
            || frame.payload_range.is_empty()
            || frame.payload_range.end > source_len
            || (frame.codec == crate::codecs::AV2
                && self.index_av2_sources(frame, draft, graph).is_none())
            || !matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            )
            || record.is_none_or(|r| {
                r.inspection_only
                    || r.config.is_none()
                    || r.clock().is_none()
                    || r.status == crate::ingest::mp4::Mp4DescriptionStatus::Invalid
            })
        {
            self.invalid.push(frame.id);
        }
        if let Some(r) = record {
            let impact = match draft.container_configs.mp4.video_edit(r) {
                Some(Mp4VideoEdit::Excluded) => EditImpact::Excluded,
                Some(Mp4VideoEdit::Visible { trimmed: true, .. }) => EditImpact::Trimmed,
                Some(Mp4VideoEdit::Unsupported(reason)) => EditImpact::Unsupported(reason),
                Some(Mp4VideoEdit::Visible { .. })
                    if draft.container_configs.mp4.needs_retiming(r) =>
                {
                    EditImpact::Retimed
                }
                None if frame.kind == FrameKind::Audio => {
                    if let Some(error) = draft.container_configs.mp4.audio_edit_error(r) {
                        EditImpact::Unsupported(error.reason())
                    } else if r
                        .audible_samples
                        .as_ref()
                        .is_some_and(|samples| samples.is_empty())
                    {
                        EditImpact::Excluded
                    } else {
                        EditImpact::Intact
                    }
                }
                _ => EditImpact::Intact,
            };
            if self
                .edits
                .last()
                .map_or(EditImpact::Intact, |&(_, previous)| previous)
                != impact
            {
                self.edits.push((frame.id, impact));
            }
            // au02 activation can occur in mdat. Only index configurations
            // actually used by a sample, not every physical declaration.
            if frame.codec == crate::codecs::AV2
                && let Some(cfg) = r.config
                && self.av2_runs.last().is_none_or(|&(_, prior)| prior != cfg)
            {
                self.av2_runs.push((frame.id, cfg));
            }
            if let Some((dts, epoch, codec)) = &self.previous
                && (r.gap_before
                    || *dts > r.dts_ns
                    || *epoch != r.discontinuity_sequence
                    || *codec != frame.codec)
            {
                self.cuts.push(frame.id);
            }
            if frame.codec == crate::codecs::AV2 {
                if frame.kind == FrameKind::VideoKey {
                    self.av2_unchecked_start = Some(r.dts_ns);
                }
                if let Some(start) = self.av2_unchecked_start
                    && Av2RemuxClock::needs_check(
                        start,
                        self.previous.as_ref().map(|p| p.0),
                        r.dts_ns,
                        r.pts_ns,
                    )
                {
                    self.av2_clock_checks.push(frame.id);
                    self.av2_unchecked_start = None;
                }
            }
            self.previous = Some((r.dts_ns, r.discontinuity_sequence, frame.codec.clone()));
        }
    }

    fn index_av2_sources(
        &mut self,
        frame: &MediaFrame,
        draft: &crate::ingest::IngestDraft,
        graph: &crate::presentation::PresentationIndex,
    ) -> Option<()> {
        if frame.kind == FrameKind::VideoKey {
            self.av2_floor = Some(frame.id);
        }
        let Some(floor) = self.av2_floor else {
            // A mid-stream prefix cannot be selected for independent replay.
            return Some(());
        };
        let mut earliest = floor;
        for cfg in graph
            .actions_for_record(frame.id)
            .filter_map(|a| a.configuration)
        {
            for unit in &graph.configuration(cfg)?.units {
                let source = draft.sub_units.get(unit.0 as usize)?.frame_id;
                if source < earliest
                    && draft.frames.get(source.0 as usize)?.kind != FrameKind::Config
                {
                    earliest = source;
                }
            }
        }
        if earliest < floor {
            self.av2_preroll.push((frame.id, earliest));
            self.av2_floor = Some(earliest);
        }
        Some(())
    }

    fn within(&self, range: ExportRange) -> Option<(FrameId, FrameId, usize)> {
        let a = self
            .samples
            .partition_point(|(id, _)| (id.0 as usize) < range.start_frame);
        let b = self
            .samples
            .partition_point(|(id, _)| id.0 as usize <= range.end_frame);
        if a >= b {
            return None;
        }
        let before = a.checked_sub(1).map_or(0, |i| self.samples[i].1);
        Some((
            self.samples[a].0,
            self.samples[b - 1].0,
            self.samples[b - 1].1 - before,
        ))
    }

    /// Only a movie can carry the source edit. Do not let a rewind make an
    /// entirely excluded selection appear to contain presented pictures.
    fn needs_video_edit(
        &self,
        first: FrameId,
        last: FrameId,
        requested: FrameId,
        target: ExportTarget,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<bool> {
        let edit = self.edits.partition_point(|&(id, _)| id <= first);
        let mut needed = false;
        let mut excluded = false;
        for &(id, impact) in self.edits.range(edit.saturating_sub(1)..) {
            if id > last {
                break;
            }
            checkpoint()?;
            excluded = matches!(impact, EditImpact::Excluded) && id <= requested;
            let reason = match impact {
                EditImpact::Intact => continue,
                EditImpact::Retimed => {
                    needed |= !matches!(target, ExportTarget::Av2AnnexB(_));
                    continue;
                }
                EditImpact::Unsupported(reason) => reason,
                _ if !matches!(target, ExportTarget::Av2AnnexB(_)) => {
                    needed = true;
                    continue;
                }
                EditImpact::Excluded => "excludes the sample",
                EditImpact::Trimmed => "trims the sample",
            };
            return Err(AnalyzerError::InvalidRange(format!(
                "MP4 video edit at sample #{} {reason}",
                id.max(first).0
            )));
        }
        if excluded {
            return Err(AnalyzerError::InvalidRange(format!(
                "MP4 video edit at sample #{} excludes the sample",
                requested.0
            )));
        }
        Ok(needed)
    }

    /// The muxer can keep whole priming packets only when the selected
    /// interval reaches audible PCM. The last packet may itself be padding.
    fn check_audio_edit(&self, first: FrameId, last: FrameId) -> AnalyzerResult<()> {
        let edit = self.edits.partition_point(|&(id, _)| id <= first);
        let mut audible = edit == 0;
        for &(id, impact) in self.edits.range(edit.saturating_sub(1)..) {
            if id > last {
                break;
            }
            match impact {
                EditImpact::Unsupported(reason) => {
                    return Err(AnalyzerError::InvalidRange(format!(
                        "MP4 audio edit at sample #{}. {reason}",
                        id.max(first).0
                    )));
                }
                EditImpact::Excluded => {}
                _ => audible = true,
            }
        }
        if !audible {
            return Err(AnalyzerError::InvalidRange(
                "MP4 audio selection contains only priming or padding".into(),
            ));
        }
        Ok(())
    }

    fn check(&self, first: FrameId, last: FrameId) -> AnalyzerResult<()> {
        let bad = self.invalid.partition_point(|&id| id < first);
        if let Some(id) = self.invalid.get(bad).filter(|&&id| id <= last) {
            return Err(AnalyzerError::InvalidRange(format!(
                "MP4 sample #{} is damaged, unsupported or has no effective configuration",
                id.0
            )));
        }
        let cut = self.cuts.partition_point(|&id| id <= first);
        if let Some(id) = self.cuts.get(cut).filter(|&&id| id <= last) {
            return Err(AnalyzerError::InvalidRange(format!(
                "MP4 timeline or codec changes at sample #{}. Select one continuous interval",
                id.0
            )));
        }
        Ok(())
    }

    fn check_av2_clock(
        &self,
        session: &AnalysisSession,
        first: FrameId,
        last: FrameId,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<()> {
        let check = self.av2_clock_checks.partition_point(|&id| id < first);
        if self.av2_clock_checks.get(check).is_none_or(|&id| id > last) {
            return Ok(());
        }
        let mut clock = Av2RemuxClock::default();
        let start = self.samples.partition_point(|&(id, _)| id < first);
        let end = self.samples.partition_point(|&(id, _)| id <= last);
        for &(id, _) in self.samples.range(start..end) {
            checkpoint()?;
            let r = session.mp4_record(id).ok_or_else(missing)?;
            clock
                .push(
                    session.mp4_config(id).ok_or_else(missing)?,
                    r.dts_ns,
                    r.pts_ns,
                )
                .diagnose(AnalyzerError::Container)?;
        }
        clock.finish().diagnose(AnalyzerError::Container)
    }

    fn video_timing(
        &self,
        session: &AnalysisSession,
        first: FrameId,
        last: FrameId,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<VideoClipTiming> {
        let origin = session.mp4_record(first).ok_or_else(missing)?;
        let mut timing = VideoClipTiming::new(origin.dts_ns);
        let start = self.samples.partition_point(|&(id, _)| id < first);
        let end = self.samples.partition_point(|&(id, _)| id <= last);
        for &(id, _) in self.samples.range(start..end) {
            checkpoint()?;
            let record = session.mp4_record(id).ok_or_else(missing)?;
            if record.init != origin.init || record.source.track_id != origin.source.track_id {
                return Err(AnalyzerError::InvalidRange(
                    "MP4 video edit spans more than one track initialization".into(),
                ));
            }
            timing
                .push(
                    record.clock().ok_or_else(missing)?,
                    record.dts_ns,
                    record.pts_ns,
                )
                .diagnose(AnalyzerError::Container)?;
        }
        Ok(timing)
    }

    fn video_start(
        &self,
        session: &AnalysisSession,
        track: TrackId,
        range: ExportRange,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<usize> {
        let (first, last, _) = self
            .within(range)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        let keys = session.clean_keyframes(track);
        let preceding_key = |id: FrameId| {
            let end = keys.partition_point(|&key| key <= id);
            end.checked_sub(1).map(|i| keys[i])
        };
        let mut start = if range.snap_to_gop_idr {
            preceding_key(first).unwrap_or(first)
        } else {
            first
        };
        if session.frame(first).ok_or_else(missing)?.codec == crate::codecs::AV2 {
            check_av2_start(session, start)?;
            // A closed random access point can still inherit in-band
            // parameters. Even an identical nclx is not the physical OPS.
            // Walk backwards once, extending the prefix whenever a selected
            // instruction consumes a parameter from before the current cut.
            let end = self.av2_preroll.partition_point(|&(id, _)| id <= last);
            for &(id, source) in self.av2_preroll.range(..end).rev() {
                checkpoint()?;
                if id < start {
                    break;
                }
                if source >= start {
                    continue;
                }
                if range.snap_to_gop_idr
                    && let Some(key) = preceding_key(source)
                {
                    start = key;
                } else {
                    return Err(AnalyzerError::InvalidRange(format!(
                        "AV2 sample #{} requires an in-band parameter from sample #{}",
                        id.0, source.0
                    )));
                }
            }
        }
        Ok(range.start_frame.min(start.0 as usize))
    }

    fn av2_runs(
        &self,
        first: FrameId,
        last: FrameId,
    ) -> (impl Iterator<Item = FrameId> + Clone + '_, usize) {
        let begin = self.av2_runs.partition_point(|&(id, _)| id <= first);
        let end = self.av2_runs.partition_point(|&(id, _)| id <= last);
        let changes = self.av2_runs.range(begin..end).map(|&(sample, _)| sample);
        (std::iter::once(first).chain(changes), 1 + end - begin)
    }

    // A file-only activation can first appear on a delta, without a new
    // stsd entry. Replay the entire cut through one validator so it sees the
    // selected key's parameters and any references used by that delta.
    fn file_entries(
        &self,
        evidence: Av2Evidence,
        session: &AnalysisSession,
        first: FrameId,
        last: FrameId,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<Av2Plan> {
        let mut entries = BTreeMap::new();
        let mut state = Av2FileValidator::default();
        let origin = session.mp4_record(first).ok_or_else(missing)?;
        let start = self.samples.partition_point(|&(id, _)| id < first);
        let end = self.samples.partition_point(|&(id, _)| id <= last);
        for &(id, _) in self.samples.range(start..end) {
            checkpoint()?;
            let record = session.mp4_record(id).ok_or_else(missing)?;
            if record.init != origin.init || record.source.track_id != origin.source.track_id {
                return Err(AnalyzerError::InvalidRange(
                    "AV2 sample descriptions span more than one track initialization".into(),
                ));
            }
            let (_, desc) = av2_entry(session, id)?;
            let entry = match entries.entry(desc.index) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(slot) => {
                    let bytes = session.source.slice_bytes(desc.range.clone())?;
                    slot.insert(
                        Av2FileRemuxEntry::decode_exact(bytes, desc.index)
                            .diagnose(AnalyzerError::Container)?,
                    )
                }
            };
            let (_, offset, sample) = video_sample(session, id)?;
            state
                .validate(entry, evidence.config(session, id), offset, &sample)
                .diagnose(AnalyzerError::Container)?;
        }
        state.finish().diagnose(AnalyzerError::Container)?;
        Ok(Av2Plan::File { entries, evidence })
    }

    fn plan_av2(
        &self,
        session: &AnalysisSession,
        first: FrameId,
        last: FrameId,
        layout: Av2Layout,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<(Av2Plan, usize)> {
        let (runs, count) = self.av2_runs(first, last);
        if !matches!(layout, Av2Layout::Pair) {
            let evidence = Av2Evidence::select(session, runs.clone(), checkpoint)?;
            if matches!(layout, Av2Layout::Grouped) || evidence != Av2Evidence::Transport {
                return Ok((
                    self.file_entries(evidence, session, first, last, checkpoint)?,
                    count,
                ));
            }
        }
        let mut slots = BTreeMap::new();
        let mut previous = None;
        for id in runs {
            checkpoint()?;
            let (declaration, desc) = av2_entry(session, id)?;
            if previous.replace(declaration) != Some(declaration) {
                check_av2_start(session, id)?;
            }
            let entry = match slots.entry(desc.index) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(slot) => {
                    let bytes = session.source.slice_bytes(desc.range.clone())?;
                    slot.insert(
                        Av2RemuxEntry::decode_exact(bytes, desc.index)
                            .diagnose(AnalyzerError::Container)?,
                    )
                }
            };
            // The pair validator checks every unprojected colour sample
            // against the original entry and the independently decoded mask.
            if let Some(config) = session.mp4_config(id) {
                entry
                    .validate_config(config)
                    .diagnose(AnalyzerError::Container)?;
            } else if !matches!(layout, Av2Layout::Pair) {
                return Err(missing());
            }
        }
        let plan = if matches!(layout, Av2Layout::Pair) {
            Av2Plan::Pair {
                colour: slots,
                alpha: BTreeMap::new(),
            }
        } else {
            self.check_av2_clock(session, first, last, checkpoint)?;
            Av2Plan::Single(slots)
        };
        Ok((plan, count))
    }
}

// Resolve tracks against the original selection. A rewind may add preroll
// on those tracks, but must never pull a different track into the movie or
// turn a selection of configuration records into an unrelated clip.
fn select_tracks(
    index: &super::ExportIndex,
    session: &AnalysisSession,
    range: ExportRange,
    selection: Option<ExportTracks>,
) -> AnalyzerResult<ExportTracks> {
    let mut tracks = ExportTracks::default();
    for track in &session.tracks {
        if selection.is_some_and(|s| !s.contains(track.id))
            || index
                .mp4
                .get(&track.id)
                .and_then(|t| t.within(range))
                .is_none()
        {
            continue;
        }
        if let Some(link) = session.mp4_av2_alpha(track.id) {
            use mp4_formats::boxes::Av2AlphaRole;
            if link.role == Av2AlphaRole::Auxiliary
                && link.valid
                && link.related_tracks.iter().any(|&id| {
                    session.mp4_av2_alpha(id).is_some_and(Mp4Av2Alpha::paired)
                        && index.mp4.get(&id).and_then(|t| t.within(range)).is_some()
                })
            {
                // A selected colour sample pulls exactly one linked sample,
                // regardless of interleaving or the caller's record bounds.
                continue;
            }
            if !link.paired() {
                // An otherwise resolved pair can be withheld before the
                // per-track export checks get a chance to name the group.
                if link.valid {
                    check_av2_essential_group(session, track.id)?;
                    if let &[peer] = &*link.related_tracks {
                        check_av2_essential_group(session, peer)?;
                    }
                }
                return Err(AnalyzerError::InvalidRange(format!(
                    "MP4 track #{} requires its associated AV2 alpha or colour track",
                    track.id.0
                )));
            }
        }
        let slot = match track.kind {
            TrackKind::Video => &mut tracks.video,
            TrackKind::Audio => &mut tracks.audio,
            _ => {
                return Err(AnalyzerError::InvalidRange(format!(
                    "Cannot remux track #{}. Select the audio or video tracks to include",
                    track.id.0
                )));
            }
        };
        if let Some(other) = slot.replace(track.id) {
            return Err(AnalyzerError::AmbiguousTracks {
                first: other.0,
                second: track.id.0,
            });
        }
    }
    if tracks == ExportTracks::default() || selection.is_some_and(|s| s != tracks) {
        return Err(AnalyzerError::InvalidTrackSelection);
    }
    Ok(tracks)
}

pub(super) fn plan(
    index: &super::ExportIndex,
    session: &AnalysisSession,
    range: ExportRange,
    target: ExportTarget,
    point: Option<crate::Av2OperatingPoint>,
    checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
) -> AnalyzerResult<PreparedExport> {
    let tracks = select_tracks(index, session, range, target.tracks())?;
    let link = tracks.video.and_then(|id| session.mp4_av2_alpha(id));
    if link.is_some() && matches!(target, ExportTarget::Av2AnnexB(_)) {
        return Err(AnalyzerError::InvalidRange(
            "A standalone AV2 stream would lose the linked alpha track".into(),
        ));
    }
    let index = &index.mp4;
    let linked = link.map(|b| alpha::Linked::new(b, index)).transpose()?;
    let mut output = ExportRange {
        snap_to_gop_idr: false,
        ..range
    };
    let mut edited = None;
    if let Some(video) = tracks.video {
        let entries = &index[&video];
        let (requested, last, _) = entries
            .within(range)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        // For an explicit point the requested suffix is either self-contained
        // or rejected. The playback key and its preroll cover all streams,
        // including an absent peer that will restart later (§3.3.5).
        if point.is_some() {
            if entries.samples.last().map(|s| s.0) != Some(last) {
                return Err(AnalyzerError::InvalidRange(
                    "AV2 layer extraction requires the end of the video track".into(),
                ));
            }
            if entries.samples.first().map(|s| s.0) == Some(requested) {
                check_av2_start(session, requested)?;
            } else {
                let (declaration, _) = av2_entry(session, requested)?;
                super::av2::check_suffix(
                    session,
                    session.frame(requested).ok_or_else(missing)?,
                    Some(declaration),
                    checkpoint,
                )?;
            }
        } else {
            output.start_frame = match &linked {
                Some(pair) => pair.start(session, entries, range, checkpoint)?,
                None => entries.video_start(session, video, range, checkpoint)?,
            };
        }
        let (first, ..) = entries
            .within(output)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        if entries.needs_video_edit(first, last, requested, target, checkpoint)? {
            entries.check(first, last)?;
            edited = Some((
                entries.video_timing(session, first, last, checkpoint)?,
                video_edit_plan(session, first).ok_or_else(missing)?,
            ));
        }
    }
    if let ExportTarget::Av2AnnexB(track) = target {
        let entries = index
            .get(&track)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        let (first, last, _) = entries
            .within(output)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        if session.frame(first).ok_or_else(missing)?.codec != crate::codecs::AV2 {
            return Err(AnalyzerError::InvalidTrackSelection);
        }
        entries.check(first, last)?;
        if let Some((id, group)) = check_av2_range(session, track, first, last)? {
            return Err(group_error(id, group));
        }
        if point.is_none() {
            check_av2_start(session, first)?;
        }
        let (runs, _) = entries.av2_runs(first, last);
        let stream = Av2StreamPlan {
            evidence: Av2Evidence::select(session, runs, checkpoint)?,
            track,
            first,
            point,
        };
        // Reconstruct incrementally during preflight, before a destination
        // exists. This also gives dry runs an exact byte count.
        let total_bytes = stream.emit(session, output, &mut std::io::sink(), checkpoint)?;
        return Ok(PreparedExport {
            plan: ExportPlan {
                requested_start: range.start_frame,
                output,
                total_bytes,
                config_count: 1,
                prefix_units: 0,
                damaged_records: 0,
                first_damaged: None,
                first_picture: Some(first),
                target,
                configurations: vec![session.mp4_av2_declaration(first).ok_or_else(missing)?],
            },
            writer: Box::new(Layout::Av2AnnexB(stream)),
        });
    }
    let mut av2 = None;
    let mut total_bytes = 0usize;
    let mut config_count = 0;
    let mut first_picture = None;
    let mut audio_start = None;
    for track in &session.tracks {
        if !tracks.contains(track.id) {
            continue;
        }
        let entries = &index[&track.id];
        let (first, last, bytes) = entries
            .within(output)
            .ok_or(AnalyzerError::InvalidTrackSelection)?;
        if track.kind == TrackKind::Video {
            first_picture = Some(first);
        }
        if let Some(description) = session
            .mp4_description(first)
            .filter(|d| d.file_only() && d.av2_config().is_none())
        {
            return Err(AnalyzerError::InvalidRange(format!(
                "MP4 clip export does not support {} sample entries",
                description.codec.short_name()
            )));
        }
        entries.check(first, last)?;
        if track.kind == TrackKind::Audio {
            entries.check_audio_edit(first, last)?;
            super::plan::check_audio_start(session, session.frame(first).ok_or_else(missing)?)?;
        }
        total_bytes = total_bytes.checked_add(bytes).ok_or_else(|| {
            AnalyzerError::InvalidRange("MP4 sample bytes exceed platform limits".into())
        })?;
        if session.frame(first).ok_or_else(missing)?.codec == crate::codecs::AV2 {
            let layout = match (
                linked.as_ref(),
                check_av2_range(session, track.id, first, last)?,
            ) {
                (Some(_), _) => Av2Layout::Pair,
                (None, Some(_)) => Av2Layout::Grouped,
                (None, None) if session.mp4_has_sap_groups(track.id, first, last) => {
                    Av2Layout::Grouped
                }
                (None, None) => Av2Layout::Single,
            };
            let (plan, count) = entries.plan_av2(session, first, last, layout, checkpoint)?;
            av2 = Some(plan);
            config_count += count;
            continue;
        }
        let config = |id| {
            session
                .mp4_record(id)
                .and_then(|r| r.config)
                .ok_or_else(missing)
        };
        let first_cfg = config(first)?;
        let last_cfg = config(last)?;
        let all = session.track_configs(track.id);
        let begin = all.partition_point(|&id| id < first_cfg);
        let end = all.partition_point(|&id| id <= last_cfg);
        if begin >= end {
            return Err(missing());
        }
        let mut audio_scale = None;
        for &id in all.range(begin..end) {
            checkpoint()?;
            match session.mp4_config(id).ok_or_else(missing)? {
                Encoded::VideoConfig { config, .. } => {
                    mp4_adapter::track::encode_video_sample_entry(config)
                        .diagnose(crate::AnalyzerError::Container)?;
                }
                Encoded::AudioConfig {
                    config,
                    audio_format,
                    ..
                } => {
                    let mut adjusted = config.as_ref().clone();
                    let start = if id == first_cfg {
                        Some(session.mp4_record(first).ok_or_else(missing)?)
                    } else {
                        None
                    };
                    let presentation =
                        clip_audio_header(&mut adjusted, audio_format.sample_rate.as_hz(), start)?;
                    let (_, scale) =
                        mp4_adapter::track::encode_audio_sample_entry(track.id.0, &adjusted)
                            .diagnose(crate::AnalyzerError::Container)?;
                    if audio_scale.replace(scale).is_some_and(|old| old != scale) {
                        return Err(AnalyzerError::InvalidRange(
                            "MP4 audio timescale changes in this range".into(),
                        ));
                    }
                    if let Some(record) = start {
                        audio_start = Some(RemuxAudioStart {
                            timescale: scale,
                            dts_ns: record.dts_ns,
                            presentation,
                        });
                    }
                    if id == last_cfg {
                        let last = session.mp4_record(last).ok_or_else(missing)?;
                        audio_start
                            .as_ref()
                            .ok_or_else(missing)?
                            .check_end(last.dts_ns, last.clock().ok_or_else(missing)?, &adjusted)
                            .map_err(|error| AnalyzerError::InvalidRange(error.to_string()))?;
                    }
                }
                _ => return Err(missing()),
            }
        }
        config_count += end - begin;
    }
    let video_edit = edited
        .map(|(timing, edit)| {
            timing
                .finish(edit, audio_start)
                .diagnose(AnalyzerError::Container)
        })
        .transpose()?;
    if let Some(pair) = &linked {
        let Some(Av2Plan::Pair { colour, alpha }) = &mut av2 else {
            return Err(missing());
        };
        let (extra, configs) =
            pair.prepare(session, output, colour, alpha, video_edit, checkpoint)?;
        total_bytes = total_bytes.checked_add(extra).ok_or_else(missing)?;
        config_count += configs;
    }
    Ok(PreparedExport {
        plan: ExportPlan {
            requested_start: range.start_frame,
            output,
            total_bytes,
            config_count,
            prefix_units: 0,
            damaged_records: 0,
            first_damaged: None,
            first_picture,
            target: ExportTarget::Mp4(tracks),
            configurations: Vec::new(),
        },
        writer: Box::new(Layout::Mp4(MoviePlan {
            tracks,
            av2,
            video_edit,
        })),
    })
}

fn video_sample(session: &AnalysisSession, id: FrameId) -> AnalyzerResult<(u32, u64, RemuxSample)> {
    let frame = session.frame(id).ok_or_else(missing)?;
    let record = session.mp4_record(id).ok_or_else(missing)?;
    let visual_groups = session.mp4_visual_groups(id);
    if let Some(kind) = visual_groups.and_then(|groups| groups.unsupported) {
        return Err(group_error(id, kind));
    }
    Ok((
        record.source.description_index,
        frame.payload_range.start as u64,
        RemuxSample {
            visual_groups: visual_groups.cloned(),
            sap_groups: session.mp4_sap_groups(id).cloned(),
            payload: session.source.slice_bytes(frame.payload_range.clone())?,
            dts_ns: record.dts_ns,
            pts_ns: record.pts_ns,
            clock: record.clock().ok_or_else(missing)?,
            is_sync: frame.kind == FrameKind::VideoKey,
            presentation: None,
        },
    ))
}

#[derive(Default)]
struct OutputTrack {
    active: Option<FrameId>,
    last_dts: Option<u64>,
}

fn clip_audio_header(
    config: &mut AudioConfig,
    rate: u32,
    first: Option<&Mp4Record>,
) -> AnalyzerResult<Option<AudioPresentation>> {
    let window = first
        .map(|record| clip_edit(record, rate))
        .transpose()?
        .flatten();
    mp4_adapter::track::apply_audio_presentation(config, window)
        .diagnose(crate::AnalyzerError::Container)
}

/// An edit starts at the original track origin. Move that interval to the
/// selected first packet, and let the muxer cap it at the new end.
fn clip_edit(record: &Mp4Record, rate: u32) -> AnalyzerResult<Option<AudioPresentation>> {
    let Some(edit) = record.presentation else {
        return Ok(None);
    };
    let start = record.sample_offset(rate).ok_or_else(missing)?;
    let played = start.saturating_sub(edit.skip_samples);
    let skip_samples = edit.skip_samples.saturating_sub(start);
    let play_samples = edit
        .play_samples
        .map(|n| {
            NonZeroU64::new(n.get().saturating_sub(played)).ok_or_else(|| {
                AnalyzerError::InvalidRange(
                    "audio starts past the end of its presentation edit".into(),
                )
            })
        })
        .transpose()?;
    Ok(Some(AudioPresentation {
        skip_samples,
        play_samples,
    }))
}

pub(super) fn emit(
    session: &AnalysisSession,
    range: ExportRange,
    movie: &MoviePlan,
    output: &mut (impl Write + Seek),
) -> AnalyzerResult<usize> {
    let mut mux = Mp4Muxer::new(output);
    if let Some(Av2Plan::Pair { .. }) = &movie.av2 {
        let layout = movie
            .tracks
            .video
            .and_then(|id| session.mp4_av2_alpha(id))
            .and_then(|pair| pair.layout)
            .ok_or_else(missing)?;
        mux = mux.with_av2_pair_layout(layout);
    }
    if let Some(edit) = movie.video_edit {
        mux = mux.with_video_presentation(edit);
    }
    let mut video = OutputTrack::default();
    let mut audio = OutputTrack::default();
    for frame in session.frames.range(range.start_frame..=range.end_frame) {
        if !movie.tracks.contains(frame.track_id) {
            continue;
        }
        let track = match frame.kind {
            FrameKind::VideoKey | FrameKind::VideoDelta => match &movie.av2 {
                Some(Av2Plan::Pair { colour, alpha }) => {
                    let mask = session
                        .mp4_av2_alpha(frame.track_id)
                        .and_then(|link| link.coded_auxiliary(frame.id))
                        .ok_or_else(missing)?;
                    mux.write_av2_pair(alpha::pair(session, frame.id, mask, colour, alpha)?)
                        .diagnose(AnalyzerError::Container)?;
                    continue;
                }
                Some(Av2Plan::File { entries, evidence }) => {
                    let (slot, offset, sample) = video_sample(session, frame.id)?;
                    let entry = entries.get(&slot).ok_or_else(missing)?;
                    mux.write_av2_file_sample(
                        entry,
                        evidence.config(session, frame.id),
                        offset,
                        sample,
                    )
                    .diagnose(AnalyzerError::Container)?;
                    continue;
                }
                _ => &mut video,
            },
            FrameKind::Audio => &mut audio,
            _ => continue,
        };
        let record = session.mp4_record(frame.id).ok_or_else(missing)?;
        let cfg = record.config.ok_or_else(missing)?;
        let config = session.mp4_config(frame.id).ok_or_else(missing)?;
        let clock = record.clock().ok_or_else(missing)?;
        if track.last_dts.is_some_and(|last| record.dts_ns < last) {
            return Err(AnalyzerError::InvalidRange(format!(
                "DTS rollback at frame #{}, select one continuous interval",
                frame.index
            )));
        }
        let mut presentation = None;
        if track.active != Some(cfg) {
            let mut header = config.clone();
            if let Encoded::AudioConfig {
                config,
                audio_format,
                ..
            } = &mut header
            {
                presentation = clip_audio_header(
                    config,
                    audio_format.sample_rate.as_hz(),
                    track.last_dts.is_none().then_some(record),
                )?;
            }
            if frame.codec == crate::codecs::AV2 {
                let Some(Av2Plan::Single(entries)) = &movie.av2 else {
                    return Err(missing());
                };
                let entry = entries
                    .get(&record.source.description_index)
                    .ok_or_else(missing)?;
                mux.write_av2_remux_config(entry, &header)
                    .diagnose(AnalyzerError::Container)?;
            } else {
                mux.write_frame(&header)
                    .diagnose(AnalyzerError::Container)?;
            }
            track.active = Some(cfg);
        }
        mux.write_sample(
            config,
            RemuxSample {
                visual_groups: None,
                sap_groups: None,
                payload: session.source.slice_bytes(frame.payload_range.clone())?,
                dts_ns: record.dts_ns,
                pts_ns: record.pts_ns,
                clock,
                is_sync: frame.kind == FrameKind::VideoKey,
                presentation,
            },
        )
        .diagnose(crate::AnalyzerError::Container)?;
        track.last_dts = Some(record.dts_ns);
    }
    let stats = mux.finish().diagnose(crate::AnalyzerError::Container)?;
    usize::try_from(stats.bytes_written)
        .map_err(|_| AnalyzerError::InvalidRange("MP4 output size exceeds platform limits".into()))
}
