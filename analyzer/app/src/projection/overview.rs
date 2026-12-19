//! Bounded read model for the source overview. Rendering a source visits its
//! tracks and the visible issues, never all frame records or syntax trees.
use std::borrow::Cow;

use analyzer_core::{
    DiagnosticGroup, DiagnosticIssue, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind,
    HttpDirection, InputFormat, MediaTrack, SessionOrigin, SessionSummary, TrackKind,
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
    pub open: AppCommand,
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
    pub issues: Vec<&'a DiagnosticIssue>,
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
                SessionOrigin::ReconstructedFlv => OverviewSource::Reconstructed,
                SessionOrigin::Recording if session.format.is_annex_b() => {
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
                let open = if let Some(first) = session.nearest_presentation(track.id, i64::MIN)
                    && view != AnalysisView::Bitstream
                {
                    if multiple {
                        // Explicit track clicks must not select the first sibling
                        // of the same kind or invent a shared RTP time origin.
                        let lanes = &self.timeline_model.presentation;
                        let anchor = self
                            .presentation_position()
                            .and_then(|(origin, at)| {
                                let lane = lanes.track(track.id)?;
                                if origin != track.id
                                    && (lane.local_clock
                                        || lanes.track(origin).is_some_and(|t| t.local_clock))
                                {
                                    return None;
                                }
                                Some(lane.covering(at).map_or(
                                    EntityAnchor::TrackTime {
                                        track: track.id,
                                        pts_us: at,
                                    },
                                    |p| EntityAnchor::Frame(p.id),
                                ))
                            })
                            .unwrap_or(EntityAnchor::Frame(first));
                        AppCommand::OpenInView { view, anchor }
                    } else {
                        AppCommand::SetAnalysisView(view)
                    }
                } else {
                    AppCommand::OpenInView {
                        view: AnalysisView::Bitstream,
                        anchor: records
                            .first()
                            .copied()
                            .map_or(EntityAnchor::TrackConfig(track.id), EntityAnchor::Frame),
                    }
                };
                OverviewTrack {
                    track,
                    initialization: records
                        .first()
                        .filter(|_| multiple)
                        .and_then(|id| session.mp4_record(*id))
                        .map(|r| r.init),
                    records: records.len(),
                    open,
                }
            })
            .collect();
        let issue_groups: Vec<OverviewIssueGroup> = session
            .diagnostic_groups()
            .into_iter()
            .map(|group| {
                let track_label = group
                    .track_id
                    .and_then(|id| session.track(id).map(|t| t.label.clone()));
                let open_occurrences = AppCommand::OpenInView {
                    view: AnalysisView::Bitstream,
                    anchor: EntityAnchor::Issue(group.worst_issue_id),
                };
                let open_worst = match (group.code.as_str(), group.worst_frame_id) {
                    ("DTS_ROLLBACK", Some(frame))
                        if matches!(session.format, InputFormat::Flv | InputFormat::Mp4) =>
                    {
                        AppCommand::TraceDecodeTime(frame)
                    }
                    ("CORRUPTED_FRAME", Some(frame)) => {
                        AppCommand::TraceFrame { frame, http: false }
                    }
                    _ => open_occurrences.clone(),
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
        let issues: Vec<&DiagnosticIssue> = issue_groups
            .iter()
            .take(5)
            .filter_map(|item| {
                session
                    .diagnostics
                    .get(item.group.worst_issue_id.0 as usize)
            })
            .collect();
        let evidence = issue_groups
            .iter()
            .filter(|item| matches!(item.group.code.as_str(), "CORRUPTED_FRAME" | "DTS_ROLLBACK"))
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
            issues,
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
            let title = if session.origin == SessionOrigin::ReconstructedFlv {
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
        if self.session.format == InputFormat::Flv && !self.session.frames.is_empty() {
            return OverviewClock::DecodeMillis(self.session.summary.duration_ms);
        }
        if self.session.format == InputFormat::Mp4 && self.session.has_decode_clock() {
            return OverviewClock::MediaDuration {
                millis: self.session.summary.duration_ms,
                presentations: self.session.mp4_presentation_count(),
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
            && session.http_stream(HttpDirection::Rx).is_some()
            && !record.payload_range.is_empty()
            && !session
                .http_media_spans(record.payload_range.start..record.payload_range.start + 1)
                .is_empty()
        {
            actions.push(EvidenceAction {
                label: t!("evidence_http").into(),
                command: AppCommand::TraceFrame { frame, http: true },
            });
        }
        if self.analysis_view != AnalysisView::Timing {
            let rollback = session
                .frame_diagnostics(frame)
                .any(|d| d.code == "DTS_ROLLBACK");
            actions.push(EvidenceAction {
                label: if rollback {
                    t!("guide_dts_regression")
                } else {
                    t!("action_timing")
                }
                .into(),
                command: if rollback
                    && matches!(self.session.format, InputFormat::Flv | InputFormat::Mp4)
                {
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
    use analyzer_core::{
        AnalysisSession, ByteSource, ClockDomain, FrameTime, SessionBuilder, TrackId, demo, ingest,
    };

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
        let tab = tab(
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap(),
        );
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
    fn overview_keeps_partial_capture_scope_and_uses_only_available_evidence() {
        let mut tab = tab(demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap());
        let model = tab.overview();
        let frame = model.evidence.unwrap();
        assert_eq!(model.tracks.len(), 3);
        assert_eq!(model.issues.len(), 2);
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
                .snapshot(source.clone(), input);
            tab(session).overview_clock()
        };
        assert_eq!(
            project(InputFormat::Flv, &mut draft),
            OverviewClock::DecodeMillis(0)
        );
        assert_eq!(
            project(InputFormat::Pcap, &mut draft),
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
            project(InputFormat::Ivf, &mut draft),
            OverviewClock::PresentationMicros(1501)
        );
        for id in [FrameId(3), FrameId(5)] {
            draft.frame_times.get_mut(&id).unwrap().domain =
                ClockDomain::RtpClock { clock_rate: 90_000 };
        }
        assert_eq!(
            project(InputFormat::Pcap, &mut draft),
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
        let mut tab = tab(
            SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording)
                .snapshot(source, &mut draft),
        );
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

    fn long_gop_session(late_error: bool) -> (AnalysisSession, Option<FrameId>) {
        let demo =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let key = demo
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .clone();
        let video_track = demo.track(key.track_id).unwrap().clone();
        let mut draft = ingest::IngestDraft {
            tracks: vec![video_track],
            ..Default::default()
        };
        let mut push = |ts: i64, kind: FrameKind, is_corrupted: bool| -> FrameId {
            let idx = draft.frames.len();
            let id = FrameId(idx as u32);
            draft.frames.push(analyzer_core::MediaFrame {
                id,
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
            id
        };
        let mut ts = 0i64;
        for i in 0..=65usize {
            if i > 0 {
                let interval = match i {
                    1 => 4_033,
                    65 => 8_333,
                    n => 4_033 + ((n - 1) as i64) * 4_300 / 64,
                };
                let target = ts + interval;
                let mut cur = ts + 250;
                while cur < target {
                    push(cur, FrameKind::VideoDelta, false);
                    cur += 250;
                }
                ts = target;
            }
            push(ts, FrameKind::VideoKey, false);
        }
        let bad_frame = late_error.then(|| push(ts - 50, FrameKind::VideoDelta, true));
        let source = ByteSource::from_bytes("long-gop.flv", Vec::new().into());
        let session =
            SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording).finish(source, draft);
        (session, bad_frame)
    }

    #[test]
    fn info_only_long_gop_recording_keeps_keyframes_and_exposes_grouped_navigation() {
        let (session, _) = long_gop_session(false);
        let tab = tab(session);
        let images = tab.overview_images();
        assert!(!images.keyframes.is_empty());

        let model = tab.overview();
        assert_eq!(model.actionable_count, 0);
        assert_eq!(model.advisory_count, 65);
        assert_eq!(model.actionable_group_count, 0);
        assert_eq!(model.advisory_group_count, 1);
        assert_eq!(model.total_issue_count, 65);
        assert_eq!(model.evidence, None);
        assert_eq!(model.issue_groups.len(), 1);

        let group = &model.issue_groups[0];
        assert_eq!(group.group.code, "LONG_GOP");
        assert_eq!(group.group.severity, DiagnosticSeverity::Info);
        assert_eq!(group.group.count, 65);
        assert_eq!(group.group.min_measured_ms, Some(4_033));
        assert_eq!(group.group.max_measured_ms, Some(8_333));
        assert_eq!(group.group.threshold_ms, Some(4_000));
        assert_eq!(
            group.open_worst,
            AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor: EntityAnchor::Issue(group.group.worst_issue_id),
            }
        );
        for i in 0..65 {
            assert_eq!(
                group.open_issue(i),
                Some(AppCommand::OpenInView {
                    view: AnalysisView::Bitstream,
                    anchor: EntityAnchor::Issue(group.group.issue_ids[i]),
                })
            );
        }
        assert_eq!(group.open_issue(65), None);

        let guide = tab.context_guide();
        assert_eq!(guide.title, t!("guide_start_track"));
        let body = guide.body.to_ascii_lowercase();
        assert!(!body.contains("corrupt") && !body.contains("problem"));
    }

    #[test]
    fn mixed_overview_prioritizes_late_errors_ahead_of_early_long_gop_observations() {
        let (session, bad_frame) = long_gop_session(true);
        let bad_frame = bad_frame.unwrap();
        let tab = tab(session);
        let images = tab.overview_images();
        assert!(images.keyframes.is_empty());

        let model = tab.overview();
        assert_eq!(model.actionable_count, 2);
        assert_eq!(model.advisory_count, 65);
        assert_eq!(model.actionable_group_count, 2);
        assert_eq!(model.advisory_group_count, 1);
        assert_eq!(model.total_issue_count, 67);
        assert_eq!(model.evidence, Some(bad_frame));
        assert_eq!(model.issue_groups.len(), 3);

        assert_eq!(model.issue_groups[0].group.code, "CORRUPTED_FRAME");
        assert_eq!(
            model.issue_groups[0].open_worst,
            AppCommand::TraceFrame {
                frame: bad_frame,
                http: false
            }
        );
        assert_eq!(model.issue_groups[1].group.code, "DTS_ROLLBACK");
        assert_eq!(
            model.issue_groups[1].open_worst,
            AppCommand::TraceDecodeTime(bad_frame)
        );
        assert_eq!(model.issue_groups[2].group.code, "LONG_GOP");
        assert_eq!(model.issue_groups[2].group.count, 65);
        assert_eq!(model.issue_groups[2].group.issue_ids.len(), 65);
        assert!(model.issue_groups[2].open_issue(64).is_some());
    }
}
