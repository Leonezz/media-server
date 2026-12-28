//! Bounded read model for the source overview. Rendering a source visits its
//! tracks and the visible issues, never all frame records or syntax trees.
use std::borrow::Cow;

use analyzer_core::{
    DiagnosticEvidence, DiagnosticGroup, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind,
    MediaTrack, SessionOrigin, SessionSummary, TrackCapabilityReason, TrackGopStats, TrackKind,
    WireDirection,
};
use rust_i18n::t;

use crate::{AnalysisView, AppCommand, ListViewTab, SessionState, TransportView};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverviewClock {
    DecodeMillis(i64),
    PresentationMicros(i64),
    MediaDuration { millis: i64, presentations: usize },
    TrackLocal,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverviewSource {
    Indexing,
    Partial,
    Frozen,
    Following,
    Pinned,
    Captured,
    Reconstructed,
    Elementary,
    Recording,
}

/// The poster has its own frame identity. Displaying a clean precedent
/// must not change the damaged record being investigated.
pub struct OverviewImages {
    pub selected: Option<FrameId>,
    pub poster: Option<FrameId>,
    pub keyframes: Vec<FrameId>,
}

pub struct OverviewTrack<'a> {
    pub track: &'a MediaTrack,
    /// Distinguishes repeated MP4 track IDs across initialization segments.
    pub initialization: Option<analyzer_core::PacketId>,
    pub records: usize,
    pub indexed_samples: usize,
    pub declared_samples: Option<u64>,
    pub gop_stats: Option<TrackGopStats>,
    pub status: Option<String>,
    pub status_reason: Option<String>,
    pub open: AppCommand,
}

/// Format a track capability reason in the active UI locale.
pub fn format_track_capability_reason(reason: &TrackCapabilityReason) -> String {
    match reason {
        TrackCapabilityReason::Encrypted {
            sample_entry,
            original_format: Some(original),
        } => t!(
            "overview_track_reason_encrypted_orig",
            sample_entry = sample_entry,
            original = original
        )
        .into_owned(),
        TrackCapabilityReason::Encrypted {
            sample_entry,
            original_format: None,
        } => t!(
            "overview_track_reason_encrypted",
            sample_entry = sample_entry
        )
        .into_owned(),
        TrackCapabilityReason::UnknownHandler { handler } => {
            t!("overview_track_reason_unknown_handler", handler = handler).into_owned()
        }
        TrackCapabilityReason::EmptySampleDescription => {
            t!("overview_track_reason_empty_stsd").into_owned()
        }
        TrackCapabilityReason::UnsupportedEsdsObjectType {
            object_type_indication,
        } => t!(
            "overview_track_reason_unsupported_oti",
            oti = format!("0x{object_type_indication:02X}")
        )
        .into_owned(),
        TrackCapabilityReason::UnsupportedSampleEntry { fourcc } => {
            t!("overview_track_reason_unsupported_entry", fourcc = fourcc).into_owned()
        }
        TrackCapabilityReason::UnsupportedEssentialGroup { grouping_type } => t!(
            "overview_track_reason_unsupported_essential_group",
            grouping_type = grouping_type
        )
        .into_owned(),
        TrackCapabilityReason::HandlerSampleEntryMismatch {
            handler,
            sample_entry,
        } => t!(
            "overview_track_reason_handler_mismatch",
            handler = handler,
            sample_entry = sample_entry
        )
        .into_owned(),
        TrackCapabilityReason::InvalidDecoderConfig { code } => {
            t!("overview_track_reason_invalid_config", code = code).into_owned()
        }
        TrackCapabilityReason::UnsupportedElementaryStream { stream_type } => t!(
            "overview_track_reason_stream_type",
            stream_type = format!("0x{stream_type:02X}")
        )
        .into_owned(),
        TrackCapabilityReason::UnidentifiedElementaryStream => {
            t!("overview_track_reason_unidentified_es").into_owned()
        }
        TrackCapabilityReason::SkippedByPlaybackSelection => {
            t!("overview_track_reason_skipped").into_owned()
        }
        TrackCapabilityReason::EmptyTrack => t!("overview_track_reason_empty").into_owned(),
        TrackCapabilityReason::NoMediaFragmentsYet => {
            t!("overview_track_reason_no_fragments").into_owned()
        }
        TrackCapabilityReason::NoPreviewDecoder { codec } => t!(
            "overview_track_reason_no_decoder",
            codec = codec.short_name()
        )
        .into_owned(),
        TrackCapabilityReason::PreviewLimit(limit) => {
            let key = format!("overview_track_reason_{}", limit.kind());
            let mut text = t!(key.as_str()).into_owned();
            if text == key {
                return reason.summary();
            }
            for (name, value) in limit.fields() {
                text = text.replace(&format!("%{{{name}}}"), &value.to_string());
            }
            text
        }
    }
}

pub struct OverviewList {
    pub list: ListViewTab,
    pub caption: String,
    pub action: Option<EvidenceAction>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OverviewIssueGroup {
    pub group: DiagnosticGroup,
    pub track_label: Option<String>,
    pub open_worst: AppCommand,
    pub open_occurrences: AppCommand,
}

impl OverviewIssueGroup {
    pub fn open_issue(&self, index: usize) -> Option<AppCommand> {
        self.open_occurrence_in(index, AnalysisView::Bitstream)
    }

    pub fn open_occurrence_in(&self, index: usize, view: AnalysisView) -> Option<AppCommand> {
        let id = self.group.issue_ids.get(index).copied()?;
        Some(AppCommand::OpenInView {
            view,
            anchor: EntityAnchor::Issue(id),
        })
    }
}

pub struct OverviewProjection<'a> {
    pub source: OverviewSource,
    pub summary: &'a SessionSummary,
    pub clock: OverviewClock,
    pub tracks: Vec<OverviewTrack<'a>>,
    pub lists: Vec<OverviewList>,
    pub issue_groups: Vec<OverviewIssueGroup>,
    pub actionable_count: usize,
    pub advisory_count: usize,
    pub actionable_group_count: usize,
    pub advisory_group_count: usize,
    pub total_issue_count: usize,
    pub evidence: Option<FrameId>,
}

pub struct EvidenceAction {
    pub label: String,
    pub command: AppCommand,
}

impl SessionState {
    pub fn overview_images(&self) -> OverviewImages {
        let selected = match self.stage_data {
            crate::StageDataKind::Video { frame_id, .. } => Some(frame_id),
            _ => None,
        };
        // A source with actionable errors or warnings replaces the thumbnail
        // strip with evidence. Info-only observations keep the keyframes visible.
        let show_strip = self.session.summary.actionable_count() == 0;
        let mut keyframes = if show_strip || selected.is_none() {
            self.overview_pictures()
        } else {
            Vec::new()
        };
        let poster = match selected {
            Some(id) if self.session.frame(id).is_some_and(|f| f.is_corrupted) => {
                self.session.nearest_keyframe_before(id).or(Some(id))
            }
            Some(id) => Some(id),
            None => keyframes.first().copied(),
        };
        if !show_strip {
            keyframes.clear();
        }
        OverviewImages {
            selected,
            poster,
            keyframes,
        }
    }

    /// A bounded sample of the selected video track or the first track
    /// with indexed keyframes. Never walk every frame on the UI thread.
    fn overview_pictures(&self) -> Vec<FrameId> {
        let session = &self.session;
        let selected = self
            .inspected_frame()
            .and_then(|id| session.frame(id))
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
        let Some(keys) = selected
            .map(|f| f.track_id)
            .into_iter()
            .chain(
                session
                    .tracks
                    .iter()
                    .filter(|t| t.kind == TrackKind::Video)
                    .map(|t| t.id),
            )
            .map(|track| session.clean_keyframes(track))
            .find(|k| !k.is_empty())
        else {
            return Vec::new();
        };
        let n = keys.len().min(6);
        (0..n)
            .map(|i| keys[i * (keys.len() - 1) / (n - 1).max(1)])
            .collect()
    }

    pub fn overview(&self) -> OverviewProjection<'_> {
        let session = &self.session;
        let source = if let Some(coverage) = self.coverage {
            if coverage.task.is_some() {
                OverviewSource::Indexing
            } else {
                OverviewSource::Partial
            }
        } else if self.live.is_live {
            if self.live.paused {
                OverviewSource::Frozen
            } else if self.live.following {
                OverviewSource::Following
            } else {
                OverviewSource::Pinned
            }
        } else {
            match session.origin {
                SessionOrigin::LiveTransport => OverviewSource::Captured,
                SessionOrigin::Reconstructed => OverviewSource::Reconstructed,
                SessionOrigin::Recording if session.format.uses_start_codes() => {
                    OverviewSource::Elementary
                }
                SessionOrigin::Recording => OverviewSource::Recording,
            }
        };
        let multiple = |kind| {
            session
                .tracks
                .iter()
                .filter(|t| t.kind == kind)
                .nth(1)
                .is_some()
        };
        let many_audio = multiple(TrackKind::Audio);
        let many_video = multiple(TrackKind::Video);
        let first_init = session.tracks.iter().find_map(|track| track.init_packet);
        let many_inits = first_init.is_some_and(|first| {
            session
                .tracks
                .iter()
                .filter_map(|track| track.init_packet)
                .any(|init| init != first)
        });
        let tracks = session
            .tracks
            .iter()
            .map(|track| {
                let (view, multiple) = match track.kind {
                    TrackKind::Audio => (AnalysisView::Audio, many_audio),
                    TrackKind::Video => (AnalysisView::Video, many_video),
                    _ => (AnalysisView::Bitstream, false),
                };
                let records = session.track_frames(track.id);
                let indexed_samples = session.indexed_samples(track.id);
                let (declared_samples, status, status_reason) =
                    if let Some(capabilities) = session.track_capabilities(track.id) {
                        let status = if !capabilities.indexed {
                            Some(if capabilities.syntax_inspectable {
                                t!("overview_track_syntax_only").into_owned()
                            } else {
                                t!("overview_track_not_indexed").into_owned()
                            })
                        } else if !self.playback.can_preview(session, track.id) {
                            Some(t!("overview_track_no_preview").into_owned())
                        } else {
                            None
                        };
                        let status_reason = capabilities
                            .reason
                            .as_ref()
                            .map(format_track_capability_reason);
                        (
                            track
                                .container_info
                                .as_ref()
                                .and_then(|info| info.declared_sample_count),
                            status,
                            status_reason,
                        )
                    } else {
                        let status = (indexed_samples > 0
                            && view != AnalysisView::Bitstream
                            && !self.playback.can_preview(session, track.id))
                        .then(|| t!("overview_track_no_preview").into_owned());
                        (None, status, None)
                    };
                let open = if indexed_samples > 0
                    && let Some(anchor) = self.media_track_anchor(track.id)
                    && view != AnalysisView::Bitstream
                {
                    if multiple {
                        AppCommand::OpenInView { view, anchor }
                    } else {
                        AppCommand::SetAnalysisView(view)
                    }
                } else {
                    AppCommand::OpenInView {
                        view: AnalysisView::Bitstream,
                        anchor: if session.track_capabilities(track.id).is_some() {
                            EntityAnchor::TrackConfig(track.id)
                        } else {
                            records
                                .first()
                                .copied()
                                .map_or(EntityAnchor::TrackConfig(track.id), EntityAnchor::Frame)
                        },
                    }
                };
                OverviewTrack {
                    track,
                    initialization: if multiple || many_inits {
                        records
                            .first()
                            .and_then(|id| session.queries().container()?.initialization(*id))
                            .or(track.init_packet)
                    } else {
                        None
                    },
                    records: records.len(),
                    indexed_samples,
                    declared_samples,
                    gop_stats: session.track_gop_stats(track.id),
                    status,
                    status_reason,
                    open,
                }
            })
            .collect();
        let evidence_for = |group: &DiagnosticGroup| {
            session
                .diagnostics
                .get(group.worst_issue_id.0 as usize)?
                .evidence
        };
        let issue_groups: Vec<OverviewIssueGroup> = session
            .diagnostic_groups()
            .iter()
            .cloned()
            .map(|group| {
                let track_label = group
                    .track_id
                    .and_then(|id| session.track(id).map(|t| t.label.clone()));
                let open_occurrences = AppCommand::OpenProblemGroup {
                    key: group.key(),
                    issue: Some(group.worst_issue_id),
                };
                let open_worst = if group.count > 1 {
                    open_occurrences.clone()
                } else {
                    match (evidence_for(&group), group.worst_frame_id) {
                        (Some(DiagnosticEvidence::DecodeOrder { .. }), Some(frame))
                            if session.has_decode_clock() =>
                        {
                            AppCommand::TraceDecodeTime(frame)
                        }
                        (Some(DiagnosticEvidence::RecordIntegrity), Some(frame)) => {
                            AppCommand::TraceFrame { frame, http: false }
                        }
                        _ => AppCommand::OpenInView {
                            view: AnalysisView::Bitstream,
                            anchor: EntityAnchor::Issue(group.worst_issue_id),
                        },
                    }
                };
                OverviewIssueGroup {
                    group,
                    track_label,
                    open_worst,
                    open_occurrences,
                }
            })
            .collect();
        let actionable_group_count = issue_groups
            .iter()
            .filter(|item| item.group.severity != DiagnosticSeverity::Info)
            .count();
        let advisory_group_count = issue_groups.len() - actionable_group_count;
        let evidence = issue_groups
            .iter()
            .filter(|item| evidence_for(&item.group).is_some())
            .find_map(|item| item.group.worst_frame_id);
        let actionable_count = session.summary.actionable_count();
        let advisory_count = session.summary.info_count;
        let total_issue_count = session.diagnostics.len();
        OverviewProjection {
            source,
            summary: &session.summary,
            clock: self.overview_clock(),
            tracks,
            lists: self.overview_lists(),
            issue_groups,
            actionable_count,
            advisory_count,
            actionable_group_count,
            advisory_group_count,
            total_issue_count,
            evidence,
        }
    }

    pub(crate) fn can_browse(&self, list: ListViewTab) -> bool {
        match list {
            ListViewTab::MediaFrames => !self.session.frames.is_empty(),
            ListViewTab::Packets => !self.session.packets.is_empty(),
            ListViewTab::Transport => {
                self.transport_view != TransportView::NotCaptured
                    && !self.session.transport.is_empty()
            }
            ListViewTab::Signaling => !self.session.signaling.is_empty(),
        }
    }

    fn overview_lists(&self) -> Vec<OverviewList> {
        let session = &self.session;
        let mut rows = Vec::with_capacity(3);
        let mut row = |list, caption, label: Option<Cow<'static, str>>| {
            rows.push(OverviewList {
                list,
                caption,
                action: label.map(|label| EvidenceAction {
                    label: label.into(),
                    command: AppCommand::BrowseRecords(list),
                }),
            });
        };
        if self.can_browse(ListViewTab::Packets) {
            row(
                ListViewTab::Packets,
                t!(
                    "overview_packet_summary",
                    format = session.format.short_label(),
                    count = session.packets.len()
                )
                .into_owned(),
                Some(t!("overview_browser_packets")),
            );
        }
        let count = session.transport.len();
        if self.transport_view == TransportView::NotCaptured {
            row(
                ListViewTab::Transport,
                t!("overview_transport_absent").into(),
                None,
            );
        } else if self.can_browse(ListViewTab::Transport) {
            let title = if session.origin == SessionOrigin::Reconstructed {
                t!("overview_http_transport")
            } else {
                t!("layer_transport")
            };
            let (caption, action) = if self.transport_view == TransportView::MediaOnly {
                (
                    t!("overview_hidden", source = title, count = count).into_owned(),
                    t!("overview_restore_browse"),
                )
            } else {
                (
                    t!("overview_captured", source = title, count = count).into_owned(),
                    t!("overview_browse_transport"),
                )
            };
            row(ListViewTab::Transport, caption, Some(action));
        }
        if self.can_browse(ListViewTab::Signaling) {
            row(
                ListViewTab::Signaling,
                t!("overview_signal_summary", count = session.signaling.len()).into_owned(),
                Some(t!("overview_browse_signaling")),
            );
        }
        rows
    }

    fn overview_clock(&self) -> OverviewClock {
        if self.session.format.layout() == analyzer_core::RecordLayout::Tags
            && !self.session.frames.is_empty()
        {
            return OverviewClock::DecodeMillis(self.session.summary.duration_ms);
        }
        if self.session.format.layout() == analyzer_core::RecordLayout::Samples
            && self.session.has_decode_clock()
        {
            return OverviewClock::MediaDuration {
                millis: self.session.summary.duration_ms,
                presentations: self
                    .session
                    .queries()
                    .container()
                    .map_or(0, |c| c.presentations()),
            };
        }
        let mut extent: Option<(i64, i64)> = None;
        for lane in self.timeline_model.presentation.tracks() {
            if lane.local_clock {
                return OverviewClock::TrackLocal;
            }
            let (Some(first), Some(last)) = (lane.points().first(), lane.points().last()) else {
                continue;
            };
            extent = Some(extent.map_or((first.at, last.at), |(a, b)| {
                (a.min(first.at), b.max(last.at))
            }));
        }
        extent.map_or(OverviewClock::Unavailable, |(first, last)| {
            OverviewClock::PresentationMicros(last.saturating_sub(first))
        })
    }

    /// Shared by the overview, diagnostics and failed decodes. Each action
    /// is resolved against this source and this frame, independent of focus.
    pub fn evidence_actions(&self, frame: FrameId) -> Vec<EvidenceAction> {
        let mut actions = Vec::with_capacity(4);
        let session = &self.session;
        let Some(record) = session.frame(frame) else {
            return actions;
        };
        actions.push(EvidenceAction {
            label: t!("evidence_fields").into(),
            command: AppCommand::TraceFrame { frame, http: false },
        });
        if self.transport_view == TransportView::Full
            && session.wire_stream(WireDirection::Rx).is_some()
            && !record.payload_range.is_empty()
            && !session
                .wire_media_spans(record.payload_range.start..record.payload_range.start + 1)
                .is_empty()
        {
            actions.push(EvidenceAction {
                label: t!("evidence_http").into(),
                command: AppCommand::TraceFrame { frame, http: true },
            });
        }
        if let Some(index) = session.framing() {
            let mut link = |record, label| {
                actions.push(EvidenceAction {
                    label,
                    command: AppCommand::OpenInView {
                        view: AnalysisView::Bitstream,
                        anchor: EntityAnchor::Frame(record),
                    },
                })
            };
            if let Some(context) = index.widths.resolve(frame) {
                if let Some(source) = context.declaration {
                    link(
                        source.record,
                        t!("evidence_declaration", frame = source.record.0).into_owned(),
                    );
                }
                if let Some(rejected) = context.last_rejection {
                    link(
                        rejected.record,
                        t!("evidence_rejected", frame = rejected.record.0).into_owned(),
                    );
                }
            } else if let Some(users) = index.widths.users(frame)
                && let Some(&first) = users.first()
            {
                link(
                    first,
                    t!("evidence_first_use", frame = first.0, count = users.len()).into_owned(),
                );
            }
        }
        if self.analysis_view != AnalysisView::Timing {
            let rollback = session
                .frame_diagnostics(frame)
                .any(|d| matches!(d.evidence, Some(DiagnosticEvidence::DecodeOrder { .. })));
            actions.push(EvidenceAction {
                label: if rollback {
                    t!("guide_dts_regression")
                } else {
                    t!("action_timing")
                }
                .into(),
                command: if rollback && !self.session.format.profile.decode_fields.is_empty() {
                    AppCommand::TraceDecodeTime(frame)
                } else {
                    AppCommand::OpenInView {
                        view: AnalysisView::Timing,
                        anchor: EntityAnchor::Frame(frame),
                    }
                },
            });
        }
        if matches!(record.kind, FrameKind::VideoDelta | FrameKind::VideoKey)
            && let Some(key) = session.next_clean_keyframe(frame)
        {
            actions.push(EvidenceAction {
                label: t!("evidence_keyframe", frame = key.0).into_owned(),
                command: AppCommand::OpenInView {
                    view: AnalysisView::Video,
                    anchor: EntityAnchor::Frame(key),
                },
            });
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FileCoverage, SessionId, TaskId};
    use analyzer_inputs::{
        AnalysisSession, ByteSource, ClockDomain, FrameTime, SessionBuilder, TrackId, demo, ingest,
    };

    #[test]
    fn preview_requires_both_compatibility_and_an_installed_provider() {
        use crate::{StageDataKind, WorkspaceEngine};
        use analyzer_inputs::{Inputs, codecs};
        use analyzer_playback::{AudioProvider, Playback};

        static MP3_ONLY: &[AudioProvider] = &[AudioProvider {
            independent_substream: None,
            codec: codecs::MP3_ID,
            inspect_unit: None,
            create: || panic!("projecting a track must not construct a decoder"),
        }];
        let file = include_bytes!("../../../decode/tests/audio.mp4");
        let session = Inputs::from_bytes("test.mp4", file.as_slice().into(), None).unwrap();
        assert_eq!(session.tracks.len(), 3);
        let (empty, _) = WorkspaceEngine::new(vec![("movie".into(), None, session)]);
        let verify = |tab: &SessionState, expected: [bool; 3]| {
            let overview = tab.overview();
            assert_eq!(overview.tracks.len(), expected.len());
            for (row, preview) in overview.tracks.iter().zip(expected) {
                assert_eq!(row.status.is_none(), preview);
                let StageDataKind::Config { sections, .. } = crate::project_stage_data(
                    tab.playback,
                    &tab.session,
                    EntityAnchor::TrackConfig(row.track.id),
                ) else {
                    panic!("expected track configuration")
                };
                let entry = sections
                    .iter()
                    .flat_map(|section| &section.rows)
                    .find(|item| item.key == t!("stage_track_preview"))
                    .unwrap();
                assert_eq!(entry.value == t!("stage_track_supported"), preview);
            }
        };
        verify(empty.active_tab(), [false; 3]);
        let limited = empty.with_playback(Playback::try_new(&[], MP3_ONLY).unwrap());
        verify(limited.active_tab(), [true, false, false]);
        let tab = limited.active_tab();
        assert!(
            tab.session.tracks[1]
                .container_info
                .as_ref()
                .unwrap()
                .capabilities
                .preview_compatible
        );
        assert!(
            tab.session.tracks[2]
                .container_info
                .as_ref()
                .unwrap()
                .capabilities
                .preview_compatible
        );
    }

    #[test]
    fn preview_limit_localizes_fields_and_falls_back_to_the_provider_summary() {
        use analyzer_core::{Key, model::PreviewLimit};

        let known = PreviewLimit::new(Key::literal("unsupported_opus_mapping"), "fallback")
            .with_field(Key::literal("family"), 255);
        let text = format_track_capability_reason(&TrackCapabilityReason::PreviewLimit(known));
        assert!(text.contains("255") && !text.contains("%{"), "{text}");

        let alpha = PreviewLimit::new(Key::literal("matroska_alpha_mode"), "fallback");
        let text = format_track_capability_reason(&TrackCapabilityReason::PreviewLimit(alpha));
        assert!(
            text.contains("Matroska") && !text.contains("fallback"),
            "{text}"
        );

        let extension = PreviewLimit::new(Key::literal("custom_limit"), "unsupported mode");
        assert_eq!(
            format_track_capability_reason(&TrackCapabilityReason::PreviewLimit(extension)),
            "unsupported mode"
        );
    }

    fn tab(session: AnalysisSession) -> SessionState {
        SessionState::new(SessionId(1), "test".into(), None, false, session).0
    }

    #[test]
    fn a_damaged_poster_falls_back_without_selecting_or_decoding_hidden_pictures() {
        let mut tab = tab(demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap());
        let bad = tab
            .session
            .frames
            .iter()
            .find(|f| f.is_corrupted)
            .unwrap()
            .id;
        tab.select_anchor(EntityAnchor::Frame(bad), true);
        let images = tab.overview_images();
        assert_eq!(images.selected, Some(bad));
        assert!(images.keyframes.is_empty());
        let previous = images.poster.unwrap();
        assert!(previous < bad);
        assert_eq!(
            tab.session.frame(previous).unwrap().track_id,
            tab.session.frame(bad).unwrap().track_id
        );
        assert_eq!(tab.selection.anchor, EntityAnchor::Frame(bad));

        tab.select_anchor(EntityAnchor::ContainerHeader, true);
        let header = tab.overview_images();
        assert_eq!(header.selected, None);
        assert_eq!(header.poster, Some(previous));
        assert!(header.keyframes.is_empty());
    }

    #[test]
    fn overview_samples_the_keyframe_index_without_duplicates_or_damaged_records() {
        let tab = tab(analyzer_inputs::Inputs::from_bytes(
            "demo.flv",
            demo::build_demo_flv_bytes(),
            None,
        )
        .unwrap());
        let pictures = tab.overview_pictures();
        assert!(!pictures.is_empty() && pictures.len() <= 6);
        assert!(pictures.windows(2).all(|p| p[0] < p[1]));
        let keys = tab
            .session
            .clean_keyframes(tab.session.frame(pictures[0]).unwrap().track_id);
        assert_eq!(
            (pictures.first(), pictures.last()),
            (keys.first(), keys.last())
        );
        assert!(pictures.iter().all(|&id| {
            let frame = tab.session.frame(id).unwrap();
            frame.kind == FrameKind::VideoKey && !frame.is_corrupted
        }));
    }

    #[test]
    fn transport_browse_restores_hidden_records_but_cannot_recover_a_media_only_capture() {
        let sample = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let (mut engine, _) = crate::WorkspaceEngine::new(vec![("sample".into(), None, sample)]);
        let selection = engine.active_tab().selection.anchor;
        engine.reduce(AppCommand::SetStripTransport(true));
        let mut lists = engine.active_tab().overview().lists;
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].list, ListViewTab::Packets);
        assert_eq!(lists[1].list, ListViewTab::Transport);
        assert!(lists[1].caption.contains("Hidden records"));
        let browse = lists[1].action.take().unwrap().command;
        engine.reduce(browse.clone());
        let tab = engine.active_tab();
        assert_eq!(tab.analysis_view, AnalysisView::Timing);
        assert_eq!(tab.list_tab, ListViewTab::Transport);
        assert_eq!(tab.transport_view, TransportView::Full);
        assert_eq!(tab.selection.anchor, selection);
        engine.reduce(AppCommand::NavigateBack);
        engine.active_tab_mut().transport_view = TransportView::NotCaptured;
        assert!(engine.active_tab().overview().lists[1].action.is_none());
        engine.reduce(browse);
        assert_eq!(engine.active_tab().analysis_view, AnalysisView::Overview);
        assert_eq!(
            engine.active_tab().transport_view,
            TransportView::NotCaptured
        );
    }

    #[test]
    fn framing_links_navigate_both_ways_and_return_to_the_original_selection() {
        use crate::WorkspaceEngine;
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("demo".into(), None, session)]);
        engine.reduce(AppCommand::TraceFrame {
            frame: FrameId(11),
            http: false,
        });
        let original = engine.active_tab().current_position();
        for (frame, destination) in [(FrameId(11), FrameId(1)), (FrameId(1), FrameId(3))] {
            let link = AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::Frame(destination),
            };
            assert!(
                engine
                    .active_tab()
                    .evidence_actions(frame)
                    .iter()
                    .any(|a| a.command == link)
            );
            engine.reduce(link);
            assert_eq!(engine.active_tab().inspected_frame(), Some(destination));
        }
        engine.reduce(AppCommand::NavigateBack);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), original);
    }

    #[test]
    fn overview_keeps_partial_capture_scope_and_uses_only_available_evidence() {
        let mut tab = tab(demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap());
        let model = tab.overview();
        let frame = model.evidence.unwrap();
        assert_eq!(model.tracks.len(), 3);
        assert_eq!(model.issue_groups.len(), 2);
        let http = || AppCommand::TraceFrame { frame, http: true };
        assert!(
            tab.evidence_actions(frame)
                .iter()
                .any(|a| a.command == http())
        );
        tab.set_strip_transport(true);
        assert!(
            !tab.evidence_actions(frame)
                .iter()
                .any(|a| a.command == http())
        );
        tab.coverage = Some(FileCoverage {
            task: Some(TaskId(1)),
            total_bytes: 100_000,
        });
        assert_eq!(tab.overview().source, OverviewSource::Indexing);
        tab.coverage.as_mut().unwrap().task = None;
        assert_eq!(tab.overview().source, OverviewSource::Partial);
    }

    #[test]
    fn clock_types_do_not_conflate_zero_absence_or_independent_origins() {
        let source = ByteSource::from_bytes("zero.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        for frame in draft.frames.iter_mut() {
            frame.dts_ms = 0;
            frame.pts_ms = 0;
        }
        let project = |format, input: &mut ingest::IngestDraft| {
            let session = SessionBuilder::new(format, SessionOrigin::Recording)
                .snapshot(source.clone(), input)
                .unwrap();
            tab(session).overview_clock()
        };
        assert_eq!(
            project(analyzer_inputs::formats::FLV, &mut draft),
            OverviewClock::DecodeMillis(0)
        );
        assert_eq!(
            project(analyzer_inputs::formats::PCAP, &mut draft),
            OverviewClock::Unavailable
        );
        for (frame, ticks) in [(FrameId(3), 0), (FrameId(5), 1501)] {
            draft.frame_times.insert(
                frame,
                FrameTime {
                    domain: ClockDomain::MediaPts {
                        timescale: 1_000_000,
                    },
                    ticks,
                    elapsed_ticks: ticks.into(),
                    numerator: 1,
                    denominator: 1_000_000,
                },
            );
        }
        assert_eq!(
            project(analyzer_inputs::formats::IVF, &mut draft),
            OverviewClock::PresentationMicros(1501)
        );
        for id in [FrameId(3), FrameId(5)] {
            draft.frame_times.get_mut(&id).unwrap().domain =
                ClockDomain::RtpClock { clock_rate: 90_000 };
        }
        assert_eq!(
            project(analyzer_inputs::formats::PCAP, &mut draft),
            OverviewClock::TrackLocal
        );
    }

    #[test]
    fn track_links_keep_the_clicked_track_and_do_not_bridge_audio_gaps() {
        let source = ByteSource::from_bytes("tracks.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let track = TrackId(draft.tracks.len() as u32);
        let mut extra = draft
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .unwrap()
            .clone();
        extra.id = track;
        draft.tracks.push(extra);
        let frame = draft
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        frame.track_id = track;
        frame.pts_ms = 0;
        let id = frame.id;
        let mut tab = tab(SessionBuilder::new(
            analyzer_inputs::formats::FLV,
            SessionOrigin::Recording,
        )
        .snapshot(source, &mut draft)
        .unwrap());
        let open = |tab: &SessionState| tab.overview().tracks.last().unwrap().open.clone();
        for (pts_us, expected) in [
            (0, EntityAnchor::Frame(id)),
            (
                132_000,
                EntityAnchor::TrackTime {
                    track,
                    pts_us: 132_000,
                },
            ),
        ] {
            tab.selection.anchor = EntityAnchor::TrackTime {
                track: TrackId(1),
                pts_us,
            };
            assert_eq!(
                open(&tab),
                AppCommand::OpenInView {
                    view: AnalysisView::Audio,
                    anchor: expected
                }
            );
        }
    }

    #[test]
    fn overview_opens_config_only_tracks_at_the_container_and_reports_missing_preview() {
        use analyzer_core::{TrackCapabilities, TrackContainerInfo};

        let source = ByteSource::from_bytes("video.mp4", demo::build_demo_flv_bytes());
        let mut demo = ingest::flv::ingest_flv(&source).unwrap();
        let plain = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .snapshot(source.clone(), &mut demo)
            .unwrap();
        let mut track = demo
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .unwrap()
            .clone();
        let mut video = demo
            .frames
            .iter()
            .filter(|f| f.track_id == track.id)
            .cloned();
        let mut config = video.find(|f| f.kind == FrameKind::Config).unwrap();
        let mut key = video.find(|f| f.kind == FrameKind::VideoKey).unwrap();
        // Reuse the demo's frame records to exercise the projection independently
        // of MP4 parsing. Tracks without an inventory still open the config frame.
        assert_eq!(
            crate::project_stage_data(
                Default::default(),
                &plain,
                EntityAnchor::TrackConfig(track.id)
            ),
            crate::project_stage_data(Default::default(), &plain, EntityAnchor::Frame(config.id))
        );
        track.id = TrackId(0);
        track.codec = analyzer_inputs::codecs::VP9;
        track.container_info = Some(TrackContainerInfo {
            handler_fourcc: "vide".into(),
            handler_name: None,
            sample_entry_fourcc: Some("vp09".into()),
            esds_object_type_indication: None,
            language: None,
            flags: None,
            alternate_group: None,
            declared_duration_ticks: None,
            declared_duration_ms: None,
            declared_sample_count: Some(0),
            encrypted: false,
            capabilities: TrackCapabilities {
                discovered: true,
                demux_supported: true,
                indexed: false,
                syntax_inspectable: true,
                preview_compatible: false,
                reason: Some(TrackCapabilityReason::NoMediaFragmentsYet),
            },
            trak_byte_range: None,
            stsd_byte_range: None,
        });
        for (i, frame) in [&mut config, &mut key].into_iter().enumerate() {
            frame.id = FrameId(i as u32);
            frame.index = i;
            frame.track_id = track.id;
            frame.codec = track.codec.clone();
            frame.sub_units.clear();
            frame.packet_ids.clear();
        }
        let mut draft = ingest::IngestDraft {
            tracks: vec![track],
            frames: vec![config].into(),
            ..Default::default()
        };
        let snapshot = |draft: &mut ingest::IngestDraft| {
            tab(
                SessionBuilder::new(analyzer_inputs::formats::MP4, SessionOrigin::Recording)
                    .snapshot(source.clone(), draft)
                    .unwrap(),
            )
        };
        let init = snapshot(&mut draft);
        let assert_track_status = |tab: &SessionState, expected: &str| {
            let crate::StageDataKind::Config { sections, .. } = crate::project_stage_data(
                Default::default(),
                &tab.session,
                EntityAnchor::TrackConfig(TrackId(0)),
            ) else {
                panic!("expected track configuration");
            };
            let rows = &sections[0].rows;
            for (key, value) in [
                ("Sample entry", "vp09"),
                ("Demuxing", "Supported"),
                ("Native preview", "Unavailable"),
                ("Capability", expected),
            ] {
                assert!(rows.iter().any(|row| row.key == key && row.value == value));
            }
        };
        assert_track_status(&init, "Syntax only · Init only · no media fragments yet");
        let row = &init.overview().tracks[0];
        assert_eq!(row.records, 1);
        assert_eq!(row.indexed_samples, 0);
        assert_eq!(
            row.open,
            AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::TrackConfig(TrackId(0)),
            }
        );

        draft.frames.push(key);
        let capabilities = &mut draft.tracks[0]
            .container_info
            .as_mut()
            .unwrap()
            .capabilities;
        capabilities.indexed = true;
        capabilities.reason = Some(TrackCapabilityReason::NoPreviewDecoder {
            codec: analyzer_inputs::codecs::VP9,
        });
        let indexed = snapshot(&mut draft);
        assert_track_status(&indexed, "Indexed · No preview decoder for VP9");
        let row = &indexed.overview().tracks[0];
        assert_eq!(row.indexed_samples, 1);
        assert_eq!(row.status.as_deref(), Some("Native preview unavailable"));
        assert_eq!(
            row.status_reason.as_deref(),
            Some("No preview decoder for VP9")
        );
    }

    #[test]
    fn overview_exposes_unindexed_and_unknown_tracks_with_localized_reasons() {
        use analyzer_core::{
            CodecKind, MediaTrack, PacketId, TrackCapabilities, TrackContainerInfo,
        };
        let source = ByteSource::from_bytes("unknown.mp4", demo::build_demo_flv_bytes());
        let mut draft = ingest::IngestDraft {
            tracks: vec![
                MediaTrack {
                    id: TrackId(0),
                    kind: TrackKind::Audio,
                    codec: CodecKind::Unknown("MP3".to_owned()),
                    label: "MP3 · Track 2 · moov #1".to_owned(),
                    timescale: 48_000,
                    decoder_config: None,
                    width: None,
                    height: None,
                    sample_rate: Some(48_000),
                    channels: None,
                    source_track_id: Some(2),
                    init_packet: Some(PacketId(1)),
                    container_info: Some(TrackContainerInfo {
                        handler_fourcc: "soun".to_owned(),
                        handler_name: None,
                        sample_entry_fourcc: Some("mp4a".to_owned()),
                        esds_object_type_indication: Some(0x6B),
                        language: None,
                        flags: None,
                        alternate_group: Some(0),
                        declared_duration_ticks: Some(1152),
                        declared_duration_ms: Some(24),
                        declared_sample_count: Some(12),
                        encrypted: false,
                        capabilities: TrackCapabilities {
                            discovered: true,
                            demux_supported: false,
                            indexed: false,
                            syntax_inspectable: true,
                            preview_compatible: false,
                            reason: Some(TrackCapabilityReason::UnsupportedEsdsObjectType {
                                object_type_indication: 0x6B,
                            }),
                        },
                        trak_byte_range: None,
                        stsd_byte_range: None,
                    }),
                },
                MediaTrack {
                    id: TrackId(1),
                    kind: TrackKind::Unknown,
                    codec: CodecKind::Unknown("mett".to_owned()),
                    label: "Unknown track · Track 3 · moov #1".to_owned(),
                    timescale: 1000,
                    decoder_config: None,
                    width: None,
                    height: None,
                    sample_rate: None,
                    channels: None,
                    source_track_id: Some(3),
                    init_packet: Some(PacketId(1)),
                    container_info: Some(TrackContainerInfo {
                        handler_fourcc: "meta".to_owned(),
                        handler_name: None,
                        sample_entry_fourcc: Some("mett".to_owned()),
                        esds_object_type_indication: None,
                        language: None,
                        flags: None,
                        alternate_group: Some(0),
                        declared_duration_ticks: None,
                        declared_duration_ms: None,
                        declared_sample_count: Some(0),
                        encrypted: false,
                        capabilities: TrackCapabilities {
                            discovered: true,
                            demux_supported: false,
                            indexed: false,
                            syntax_inspectable: true,
                            preview_compatible: false,
                            reason: Some(TrackCapabilityReason::UnknownHandler {
                                handler: "meta".to_owned(),
                            }),
                        },
                        trak_byte_range: None,
                        stsd_byte_range: None,
                    }),
                },
            ],
            ..Default::default()
        };
        let state = tab(SessionBuilder::new(
            analyzer_inputs::formats::MP4,
            SessionOrigin::Recording,
        )
        .snapshot(source, &mut draft)
        .unwrap());
        let en = state.overview();
        assert_eq!(en.tracks.len(), 2);
        assert_eq!(en.tracks[0].declared_samples, Some(12));
        assert_eq!(en.tracks[0].indexed_samples, 0);
        assert_eq!(en.tracks[0].status.as_deref(), Some("Syntax only"));
        assert_eq!(
            en.tracks[0].status_reason.as_deref(),
            Some("Unsupported esds OTI 0x6B")
        );
        assert_eq!(
            en.tracks[0].open,
            AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::TrackConfig(TrackId(0)),
            }
        );
        assert_eq!(
            en.tracks[1].status_reason.as_deref(),
            Some("Unsupported handler meta")
        );
        assert_eq!(
            en.tracks[1].open,
            AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::TrackConfig(TrackId(1)),
            }
        );
    }

    #[test]
    fn healthy_long_gop_keeps_keyframe_strip_and_exposes_track_gop_stats() {
        use analyzer_inputs::{ByteSource, MediaFrame, ingest};

        let demo =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let mut video_track = demo.track(key.track_id).unwrap().clone();
        video_track.id = TrackId(0);
        let mut draft = ingest::IngestDraft {
            tracks: vec![video_track],
            ..Default::default()
        };
        let mut ts = 0i64;
        for interval in [0i64, 4_033, 8_333] {
            if interval > 0 {
                let target = ts + interval;
                let mut cur = ts + 250;
                while cur < target {
                    let idx = draft.frames.len();
                    draft.frames.push(MediaFrame {
                        id: FrameId(idx as u32),
                        index: idx,
                        track_id: TrackId(0),
                        dts_ms: cur,
                        pts_ms: cur,
                        kind: FrameKind::VideoDelta,
                        is_corrupted: false,
                        sub_units: Vec::new(),
                        packet_ids: Vec::new(),
                        ..key.clone()
                    });
                    cur += 250;
                }
                ts = target;
            }
            let idx = draft.frames.len();
            draft.frames.push(MediaFrame {
                id: FrameId(idx as u32),
                index: idx,
                track_id: TrackId(0),
                dts_ms: ts,
                pts_ms: ts,
                kind: FrameKind::VideoKey,
                is_corrupted: false,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..key.clone()
            });
        }
        let session = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish(
                ByteSource::from_bytes("healthy-gop.flv", Vec::new().into()),
                draft,
            )
            .unwrap();
        let state = tab(session);
        let model = state.overview();
        assert!(model.issue_groups.is_empty());
        assert_eq!(model.total_issue_count, 0);
        assert_eq!(
            model.tracks[0].gop_stats,
            Some(TrackGopStats {
                keyframe_count: 3,
                interval_count: 2,
                min_interval_ms: Some(4_033),
                max_interval_ms: Some(8_333),
            })
        );
        assert!(!state.overview_images().keyframes.is_empty());
    }

    #[test]
    fn mixed_warnings_prioritize_late_error_and_filter_group_navigation() {
        use analyzer_inputs::{ByteSource, MediaFrame, ingest};

        let demo =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let mut video_track = demo.track(key.track_id).unwrap().clone();
        video_track.id = TrackId(0);
        let mut draft = ingest::IngestDraft {
            tracks: vec![video_track],
            ..Default::default()
        };
        let mut push = |ts: i64, kind: FrameKind, is_corrupted: bool| {
            let idx = draft.frames.len();
            draft.frames.push(MediaFrame {
                id: FrameId(idx as u32),
                index: idx,
                track_id: TrackId(0),
                dts_ms: ts,
                pts_ms: ts,
                kind,
                is_corrupted,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..key.clone()
            });
            FrameId(idx as u32)
        };
        push(0, FrameKind::VideoKey, false);
        let mut ts = 0i64;
        for _ in 0..20 {
            ts += 250 + 500;
            push(ts, FrameKind::VideoDelta, false);
        }
        let late_corrupted = push(ts + 250, FrameKind::VideoDelta, true);
        let session = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish(
                ByteSource::from_bytes("mixed.flv", Vec::new().into()),
                draft,
            )
            .unwrap();
        let (mut engine, _) = crate::WorkspaceEngine::new(vec![("mixed".into(), None, session)]);
        let model = engine.active_tab().overview();
        assert_eq!(model.issue_groups.len(), 2);
        assert_eq!(model.issue_groups[0].group.code, "CORRUPTED_FRAME");
        assert_eq!(model.issue_groups[1].group.code, "PTS_DISCONTINUITY");
        assert_eq!(model.issue_groups[1].group.count, 20);
        assert_eq!(model.evidence, Some(late_corrupted));

        let pts_key = model.issue_groups[1].group.key();
        let first_pts_id = model.issue_groups[1].group.issue_ids[0];
        let second_pts_id = model.issue_groups[1].group.issue_ids[1];
        engine.reduce(AppCommand::OpenProblemGroup {
            key: pts_key.clone(),
            issue: Some(first_pts_id),
        });
        assert_eq!(
            engine.active_tab().problem_group_filter.as_ref(),
            Some(&pts_key)
        );
        assert_eq!(engine.active_tab().problem_list().len(), 20);
        engine.reduce(AppCommand::StepProblem { forward: true });
        assert_eq!(
            engine.active_tab().selection.selected_issue,
            Some(second_pts_id)
        );
        engine.reduce(AppCommand::ClearProblemGroupFilter);
        assert!(engine.active_tab().problem_group_filter.is_none());
        assert_eq!(engine.active_tab().problem_list().len(), 21);
    }
}
