//! A location always identifies its coordinate system. A pending request
//! follows its original track even if the user inspects another track.
use analyzer_core::{
    AnalysisEntity, AnalysisKey, EntityAnchor, FrameId, InspectTarget, TrackId,
    presentation::{DisplayEventId, PictureId},
};
use analyzer_playback::VideoSelection;
use wire_codec::NodeId;

use super::SessionState;
use crate::{AnalysisView, AppEffect, ByteDomain, InspectorDataMode, InspectorTab};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeTarget {
    pub track: TrackId,
    pub pts_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeMatch {
    Nearest(FrameId),
    Gap,
    Indexing,
    Outside,
    NoClock,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    Record(FrameId),
    Video(AnalysisKey),
    Time(TimeTarget),
    Byte {
        domain: ByteDomain,
        offset: usize,
    },
    Bit {
        domain: ByteDomain,
        offset: usize,
        bit: u8,
    },
    Field {
        target: InspectTarget,
        id: NodeId,
    },
}

impl SessionState {
    /// Resolve a picture at its producer or a display at its trigger. The key
    /// retains the snapshot identity until the user confirms the destination.
    pub fn video_location(&self, query: &str) -> Option<(Location, crate::VideoPin)> {
        let (kind, number) = query.trim().split_once(':')?;
        let number = number.trim();
        let id = number.strip_prefix('#').unwrap_or(number).parse().ok()?;
        let selection = match kind {
            "picture" => VideoSelection::Picture(PictureId(id)),
            "display" => VideoSelection::Display(DisplayEventId(id)),
            _ => return None,
        };
        let frame = self
            .session
            .presentation()
            .action(selection.action(&self.session)?)?
            .record;
        let pin = crate::VideoPin { frame, selection };
        Some((Location::Video(pin.analysis_key(&self.session)?), pin))
    }

    pub fn timed_display(&self, target: TimeTarget) -> Option<crate::VideoStep> {
        let lane = self.timeline_model.presentation.track(target.track)?;
        let point = lane.hit(target.pts_ms.checked_mul(1_000)?)?;
        point.display?;
        point.video_step(&self.session)
    }

    /// Select a track with actual presentation timestamps. Config records
    /// and fabricated display spacing on raw streams do not establish a clock.
    pub fn time_target(&self, pts_ms: i64) -> Option<TimeTarget> {
        let preferred = self.presentation_position().map(|(track, _)| track);
        let kind = self.analysis_view.track_kind();
        let active = kind.and_then(|kind| self.media_track(kind));
        self.session
            .tracks
            .iter()
            .filter(|t| kind.is_none_or(|kind| t.kind == kind))
            .filter(|t| active.is_none_or(|id| t.id == id))
            .filter(|t| self.timeline_model.presentation.track(t.id).is_some())
            .min_by_key(|t| {
                (
                    Some(t.id) != preferred,
                    t.kind != analyzer_core::TrackKind::Video,
                )
            })
            .map(|track| TimeTarget {
                track: track.id,
                pts_ms,
            })
    }

    pub fn resolve_time(&self, target: TimeTarget) -> TimeMatch {
        let TimeTarget { track, pts_ms } = target;
        let Some(lane) = self.timeline_model.presentation.track(track) else {
            return TimeMatch::NoClock;
        };
        let Some(time) = pts_ms.checked_mul(1_000) else {
            return TimeMatch::Outside;
        };
        let range = lane.extent();
        if time < range.start {
            return TimeMatch::Outside;
        }
        if time > range.end
            || (time == range.end && lane.points().last().is_none_or(|p| p.at != time))
        {
            return if self.coverage.and_then(|c| c.task).is_some() {
                TimeMatch::Indexing
            } else {
                TimeMatch::Outside
            };
        }
        lane.hit(time).map_or(TimeMatch::Gap, |p| {
            let record = p.video_step(&self.session).map_or(p.id, |step| step.id);
            TimeMatch::Nearest(record)
        })
    }

    pub fn byte_location(&self, offset: usize) -> Option<Location> {
        self.address_location(offset, None)
    }

    /// Resolve one display address. The actual syntax-local byte is known
    /// only after following a packet, transport record or framing boundary.
    pub fn address_location(&self, offset: usize, bit: Option<u8>) -> Option<Location> {
        if bit.is_some_and(|bit| bit >= 8) {
            return None;
        }
        let projection = self.navigation_bytes();
        if offset >= projection.source.len() {
            return None;
        }
        let domain = projection.domain;
        (projection.to_local(offset).is_some()
            || match domain {
                ByteDomain::Media => self.session.media_byte_anchor(offset).is_some(),
                ByteDomain::Local => false,
                _ => self
                    .session
                    .wire_record_at(domain.direction()?, offset)
                    .is_some(),
            })
        .then_some(match bit {
            Some(bit) => Location::Bit {
                domain,
                offset,
                bit,
            },
            None => Location::Byte { domain, offset },
        })
    }

    pub(crate) fn locate(&mut self, location: Location) -> Vec<AppEffect> {
        let mut analysis = None;
        let location = match location {
            Location::Time(target) => match self.resolve_time(target) {
                TimeMatch::Nearest(id) => {
                    if let Some(step) = self.timed_display(target) {
                        analysis = step.analysis_key(&self.session);
                        if analysis.is_none()
                            && !step.selection.is_record_preview(&self.session, step.id)
                        {
                            return Vec::new();
                        }
                    }
                    Location::Record(id)
                }
                TimeMatch::Gap => {
                    return self.open_in_view(
                        AnalysisView::Audio,
                        EntityAnchor::TrackTime {
                            track: target.track,
                            pts_us: target.pts_ms.saturating_mul(1_000),
                        },
                    );
                }
                TimeMatch::Indexing => {
                    let Some(task_id) = self.coverage.and_then(|c| c.task) else {
                        return vec![];
                    };
                    self.requested_time = Some(target);
                    return vec![AppEffect::IndexTime {
                        task_id,
                        target: Some(target),
                    }];
                }
                _ => return vec![],
            },
            location => location,
        };
        let before = self.current_position();
        let mut effects = vec![];
        match location {
            Location::Video(key)
                if matches!(
                    key.entity,
                    AnalysisEntity::Picture(_) | AnalysisEntity::Display(_)
                ) && self.session.resolve_analysis(key).is_some() =>
            {
                self.analysis_view = AnalysisView::Video;
                effects = self.select_analysis(key, false);
            }
            Location::Record(id) if self.session.frame(id).is_some() => {
                if self.analysis_view == AnalysisView::Overview {
                    self.analysis_view = AnalysisView::Timing;
                }
                if let Some(key) = analysis {
                    effects = self.select_analysis(key, false);
                } else if self.selection.anchor != EntityAnchor::Frame(id)
                    || self.selection.analysis.is_some()
                {
                    effects = self.select_anchor(EntityAnchor::Frame(id), false);
                }
                if self.analysis_view == AnalysisView::Bitstream {
                    self.inspector_tab = InspectorTab::SyntaxHex;
                }
            }
            Location::Byte { offset, .. } | Location::Bit { offset, .. } => {
                let bit = match location {
                    Location::Bit { bit, .. } => Some(bit),
                    _ => None,
                };
                if self.address_location(offset, bit) != Some(location) {
                    return vec![];
                }
                effects = self.select_display_position(offset, bit, false);
                self.analysis_view = AnalysisView::Bitstream;
                self.inspector_tab = InspectorTab::SyntaxHex;
                self.inspector_data_mode = InspectorDataMode::ForceHex;
            }
            Location::Field { target, id }
                if self
                    .inspect_view
                    .as_ref()
                    .is_some_and(|v| v.target == target && v.tree.get(id).is_some()) =>
            {
                self.analysis_view = AnalysisView::Bitstream;
                self.inspector_tab = InspectorTab::SyntaxHex;
                self.select_syntax_node(id);
            }
            _ => return vec![],
        }
        if self.analysis_view == AnalysisView::Bitstream {
            self.ensure_field_visible();
        }
        self.live.pin();
        if self.current_position() != before {
            self.navigation.history.push(before);
        }
        effects
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppCommand, WorkspaceEngine};
    use analyzer_inputs::demo;
    fn engine() -> WorkspaceEngine {
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        WorkspaceEngine::new(vec![("demo".into(), None, session)]).0
    }

    #[test]
    fn media_hex_walks_the_entire_file_including_back_pointers() {
        use analyzer_core::EntityAnchor;
        let mut engine = engine();
        let tab = engine.active_tab_mut();
        let len = tab.session.source.len();
        let mut pointers = Vec::new();
        for offset in 0..len {
            assert_eq!(
                tab.byte_location(offset),
                Some(Location::Byte {
                    domain: ByteDomain::Media,
                    offset
                })
            );
            tab.select_display_position(offset, None, false);
            let view = tab.inspect_view.as_ref().unwrap();
            let local = tab
                .selection
                .selected_byte_offset
                .unwrap_or_else(|| panic!("no selection at {offset}"));
            assert_eq!(
                tab.byte_projection(view).to_display(local),
                Some(offset),
                "byte {offset}"
            );
            if view.target == analyzer_inputs::targets::FLV_PREVIOUS_TAG_SIZE {
                let start = offset - local;
                assert_eq!(tab.selection.anchor, EntityAnchor::SourceBytes(start));
                assert_eq!(tab.inspected_packet(), None);
                assert_eq!(tab.inspected_frame(), None);
                assert!(view.error_message.is_none());
                assert_eq!(
                    view.tree
                        .find_by_path("previous_tag_size")
                        .unwrap()
                        .span
                        .byte_range(),
                    0..4
                );
                if local == 0 {
                    pointers.push(start);
                }
            }
            assert_eq!(
                tab.adjacent_display_byte(1),
                (offset + 1 < len).then_some(offset + 1)
            );
        }
        assert_eq!(
            pointers,
            std::iter::once(9)
                .chain(tab.session.packets.iter().map(|p| p.byte_range.end))
                .collect::<Vec<_>>()
        );
        assert_eq!(tab.byte_location(len), None);
        let location = tab.byte_location(10).unwrap();
        tab.locate(location);
        let position = tab.current_position();
        assert_eq!(tab.adjacent_display_byte(-1), Some(9));
        tab.select_display_byte(8);
        tab.navigate_back();
        assert_eq!(tab.current_position(), position);
        assert_eq!(tab.adjacent_display_byte(1), Some(11));
    }

    #[test]
    fn field_and_absolute_byte_jumps_each_take_one_step_back() {
        let mut engine = engine();
        let original = engine.active_tab().current_position();
        let tab = engine.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let loc = Location::Field {
            target: view.target,
            id: view.tree.nodes[1].id,
        };
        engine.reduce(AppCommand::Locate(loc));
        let field = engine.active_tab().current_position();
        assert_eq!(field.view, AnalysisView::Bitstream);
        assert!(field.field.is_some());
        let offset = engine.active_tab().session.frames[5].byte_range.start + 1;
        let byte = engine.active_tab().byte_location(offset).unwrap();
        engine.reduce(AppCommand::Locate(byte));
        let tab = engine.active_tab();
        let projection = tab.byte_projection(tab.inspect_view.as_ref().unwrap());
        assert_eq!(
            projection.to_display(tab.selection.selected_byte_offset.unwrap()),
            Some(offset)
        );
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), field);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), original);
    }

    #[test]
    fn bit_location_is_relative_to_the_mounted_packet_across_http_framing() {
        let mut engine = engine();
        let tab = engine.active_tab_mut();
        let bytes = demo::build_demo_flv_bytes();
        let start = bytes
            .windows(8)
            .position(|p| p == [0, 0, 0, 64, 65, 154, 238, 255])
            .unwrap();
        let parts = tab.session.wire_media_spans(start..start + 4);
        assert_eq!(parts.len(), 2);
        let offset = parts[0].wire.end - 1;
        tab.select_anchor(EntityAnchor::Transport(parts[0].record), false);
        let bit = tab.address_location(offset, Some(7)).unwrap();
        tab.locate(bit);
        assert!(tab.packet_branch.is_some());
        let selected = tab.selection.selected_bit().unwrap();
        assert_eq!(selected.bit, 7);
        assert_eq!(
            tab.navigation_bytes().to_display(selected.byte as usize),
            Some(offset)
        );
        let packet = tab.current_position();
        let framing = tab.address_location(offset + 1, Some(0)).unwrap();
        tab.locate(framing);
        assert!(tab.packet_branch.is_none());
        assert_eq!(tab.selection.selected_bit().unwrap().bit, 0);
        assert_eq!(tab.adjacent_display_byte(0), Some(offset + 1));
        tab.navigate_back();
        assert_eq!(tab.current_position(), packet);
        assert_eq!(tab.selection.selected_bit(), Some(selected));
    }

    #[test]
    fn audio_time_keeps_an_uncovered_cursor_and_chooses_the_containing_frame() {
        let mut engine = engine();
        let tab = engine.active_tab_mut();
        tab.open_in_view(AnalysisView::Audio, EntityAnchor::Frame(FrameId(4)));
        let at = tab.time_target(20).unwrap();
        assert_eq!(tab.resolve_time(at), TimeMatch::Nearest(FrameId(4)));
        let missing = tab.time_target(132).unwrap();
        assert_eq!(tab.resolve_time(missing), TimeMatch::Gap);
        assert!(tab.locate(Location::Time(missing)).is_empty());
        assert!(tab.media_gap());
        assert!(tab.inspected_frame().is_none());
        assert!(tab.inspect_view.is_none());
        assert!(tab.decoded_audio_frame.is_none());
        assert_eq!(tab.presentation_position(), Some((missing.track, 132_000)));
        let neighbors = tab.gap_neighbors();
        assert!(neighbors[0].is_some() && neighbors[1].is_some());
        let gap = tab.current_position();
        tab.locate(tab.byte_location(10).unwrap());
        assert_eq!(tab.selection.anchor, EntityAnchor::SourceBytes(9));
        tab.navigate_back();
        assert_eq!(tab.current_position(), gap);
        tab.step_frame(1);
        assert_eq!(tab.inspected_frame(), neighbors[1]);
        tab.navigate_back();
        assert_eq!(tab.current_position(), gap);
        tab.step_frame(-1);
        assert_eq!(tab.inspected_frame(), neighbors[0]);
        tab.navigate_back();
        tab.navigate_back();
        assert_eq!(tab.inspected_frame(), Some(FrameId(4)));
    }

    #[test]
    fn out_of_bounds_and_changed_domains_do_not_move_the_cursor() {
        let mut engine = engine();
        let original = engine.active_tab().current_position();
        assert!(engine.active_tab().byte_location(usize::MAX).is_none());
        let goal = engine.active_tab().time_target(i64::MAX).unwrap();
        assert_eq!(engine.active_tab().resolve_time(goal), TimeMatch::Outside);
        engine.reduce(AppCommand::Locate(Location::Time(goal)));
        engine.reduce(AppCommand::Locate(Location::Byte {
            domain: ByteDomain::Sent,
            offset: 0,
        }));
        assert_eq!(engine.active_tab().address_location(0, Some(8)), None);
        for (domain, bit) in [(ByteDomain::Sent, 1), (ByteDomain::Media, 8)] {
            engine.reduce(AppCommand::Locate(Location::Bit {
                domain,
                offset: 0,
                bit,
            }));
        }
        assert_eq!(engine.active_tab().current_position(), original);
        assert!(!engine.active_tab().navigation.history.can_back());
    }
}
