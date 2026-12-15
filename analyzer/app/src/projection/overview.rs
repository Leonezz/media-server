//! Bounded read model for the source overview. Rendering a source visits its
//! tracks and the visible issues, never all frame records or syntax trees.
use analyzer_core::{
    DiagnosticIssue, EntityAnchor, FrameId, FrameKind, HttpDirection, InputFormat, MediaTrack,
    SessionOrigin, SessionSummary, TrackKind,
};

use crate::{AnalysisView, AppCommand, ListViewTab, SessionState, TransportView};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverviewClock {
    DecodeMillis(i64),
    PresentationMicros(i64),
    TrackLocal,
    Unavailable,
}

pub struct OverviewTrack<'a> {
    pub track: &'a MediaTrack,
    pub records: usize,
    pub open: AppCommand,
}

pub struct OverviewList {
    pub list: ListViewTab,
    pub caption: String,
    pub action: Option<EvidenceAction>,
}

pub struct OverviewProjection<'a> {
    pub source_label: &'static str,
    pub summary: &'a SessionSummary,
    pub clock: OverviewClock,
    pub tracks: Vec<OverviewTrack<'a>>,
    pub lists: Vec<OverviewList>,
    pub issues: Vec<&'a DiagnosticIssue>,
    pub evidence: Option<FrameId>,
}

pub struct EvidenceAction {
    pub label: String,
    pub command: AppCommand,
}

impl SessionState {
    pub fn overview(&self) -> OverviewProjection<'_> {
        let session = &self.session;
        let source_label = if let Some(coverage) = self.coverage {
            if coverage.task.is_some() {
                "Indexing · partial"
            } else {
                "Partial index"
            }
        } else if self.live.is_live {
            if self.live.paused {
                "Live · frozen snapshot"
            } else if self.live.following {
                "Live · following"
            } else {
                "Live · pinned"
            }
        } else {
            match session.origin {
                SessionOrigin::LiveTransport => "Captured stream",
                SessionOrigin::ReconstructedFlv => "Reconstructed FLV",
                SessionOrigin::Recording if session.format.is_annex_b() => "Elementary stream",
                SessionOrigin::Recording => "Recording",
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
                    records: records.len(),
                    open,
                }
            })
            .collect();
        let issues: Vec<_> = session.diagnostics.iter().take(5).collect();
        let evidence = issues
            .iter()
            .filter(|d| matches!(d.code.as_str(), "CORRUPTED_FRAME" | "DTS_ROLLBACK"))
            .find_map(|d| d.frame_id);
        OverviewProjection {
            source_label,
            summary: &session.summary,
            clock: self.overview_clock(),
            tracks,
            lists: self.overview_lists(),
            issues,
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
        let mut row = |list, caption, label: Option<&str>| {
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
                format!(
                    "{}   ·   {} {}",
                    session.format.short_label(),
                    session.packets.len(),
                    if session.packets.len() == 1 {
                        "packet"
                    } else {
                        "packets"
                    }
                ),
                Some("Browse packets"),
            );
        }
        let count = session.transport.len();
        if self.transport_view == TransportView::NotCaptured {
            row(
                ListViewTab::Transport,
                "HTTP transport   ·   Not captured (media only)".to_owned(),
                None,
            );
        } else if self.can_browse(ListViewTab::Transport) {
            let hidden = self.transport_view == TransportView::MediaOnly;
            let title = if session.origin == SessionOrigin::ReconstructedFlv {
                "HTTP transport"
            } else {
                "Transport"
            };
            let noun = if count == 1 { "record" } else { "records" };
            let state = if hidden { "hidden" } else { "captured" };
            row(
                ListViewTab::Transport,
                format!("{title}   ·   {count} {noun} {state}"),
                Some(if hidden {
                    "Restore & browse"
                } else {
                    "Browse transport"
                }),
            );
        }
        if self.can_browse(ListViewTab::Signaling) {
            row(
                ListViewTab::Signaling,
                format!(
                    "Signaling   ·   {} control {}",
                    session.signaling.len(),
                    if session.signaling.len() == 1 {
                        "message"
                    } else {
                        "messages"
                    }
                ),
                Some("Browse signaling"),
            );
        }
        rows
    }

    fn overview_clock(&self) -> OverviewClock {
        if self.session.format == InputFormat::Flv && !self.session.frames.is_empty() {
            return OverviewClock::DecodeMillis(self.session.summary.duration_ms);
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
            label: "Inspect bytes".into(),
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
                label: "Trace HTTP".into(),
                command: AppCommand::TraceFrame { frame, http: true },
            });
        }
        if self.analysis_view != AnalysisView::Timing {
            let rollback = session
                .frame_diagnostics(frame)
                .any(|d| d.code == "DTS_ROLLBACK");
            actions.push(EvidenceAction {
                label: if rollback { "DTS rollback" } else { "Timing" }.into(),
                command: AppCommand::OpenInView {
                    view: AnalysisView::Timing,
                    anchor: EntityAnchor::Frame(frame),
                },
            });
        }
        if matches!(record.kind, FrameKind::VideoDelta | FrameKind::VideoKey)
            && let Some(key) = session.next_clean_keyframe(frame)
        {
            actions.push(EvidenceAction {
                label: format!("Next key #{}", key.0),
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
    fn transport_browse_restores_hidden_records_but_cannot_recover_a_media_only_capture() {
        let sample = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let (mut engine, _) = crate::WorkspaceEngine::new(vec![("sample".into(), None, sample)]);
        let selection = engine.active_tab().selection.anchor;
        engine.reduce(AppCommand::SetStripTransport(true));
        let mut lists = engine.active_tab().overview().lists;
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].list, ListViewTab::Packets);
        assert_eq!(lists[1].list, ListViewTab::Transport);
        assert!(lists[1].caption.contains("hidden"));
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
        assert_eq!(tab.overview().source_label, "Indexing · partial");
        tab.coverage.as_mut().unwrap().task = None;
        assert_eq!(tab.overview().source_label, "Partial index");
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
}
