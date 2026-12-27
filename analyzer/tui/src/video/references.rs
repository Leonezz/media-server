//! Keep list indices local to their slice. Candidate lists exist before
//! decoding, while slot coverage is supplied only by a verified decode.
use crossterm::event::KeyCode;
use ratatui::text::Line;

use analyzer_app::{
    AnalysisView, AppCommand, ReferenceGraph, ReferenceSlot, SessionState, VideoComparison,
};
use analyzer_core::{EntityAnchor, FrameId, SliceReferences, presentation::PictureId};
use analyzer_playback::{DecodeState, prediction::UnitOrigin, regions::Slot};
use analyzer_runtime::decode::DecodedPicture;

use super::Probe;
use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean};

#[derive(Default)]
pub(super) struct References {
    pub(super) slice: Option<usize>,
    row: usize,
    page: usize,
}

enum Entry<'a> {
    List(ReferenceSlot, Option<FrameId>),
    Region(&'a Slot),
}

/// Reference-list links require a confirmed selection. A picture-only
/// decoder instead identifies the producer of a specific reconstruction.
#[derive(Clone)]
pub(super) enum Link {
    Syntax(UnitOrigin),
    Pair(ReferenceSlot, FrameId),
    Picture(PictureId),
    Collocated(FrameId),
}

impl Link {
    pub(super) fn command(self, tab: &SessionState, id: FrameId) -> Option<AppCommand> {
        let anchor = match self {
            Self::Syntax(origin) => {
                if origin.resolve(&tab.session)?.frame_id != id {
                    return None;
                }
                return Some(AppCommand::RevealUnitSource(origin));
            }
            Self::Pair(slot, target) => {
                let comparison = VideoComparison::Reference(slot);
                if target == id || tab.comparison_target(comparison)? != target {
                    return None;
                }
                return Some(if tab.video_focus.comparison == Some(comparison) {
                    // Without matching reference geometry, only the picture
                    // can be followed. A vector alone cannot locate a sample.
                    AppCommand::FollowReference {
                        from: id,
                        slot,
                        sample: None,
                    }
                } else {
                    AppCommand::SetVideoComparison(Some(comparison))
                });
            }
            Self::Picture(picture) => {
                let graph = tab.session.presentation();
                let action = graph.action(graph.picture(picture)?.producer)?;
                if let Some(&unit) = action
                    .units
                    .iter()
                    .find(|&&u| graph.action_for_unit(u).is_some_and(|a| a.id == action.id))
                {
                    EntityAnchor::SubUnit(unit)
                } else {
                    EntityAnchor::Frame(action.record)
                }
            }
            Self::Collocated(frame) => EntityAnchor::Frame(frame),
        };
        Some(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor,
        })
    }
}

impl References {
    pub(super) fn select(
        &mut self,
        probe: &Probe,
        graph: Option<&ReferenceGraph<'_>>,
        pinned: Option<ReferenceSlot>,
    ) {
        self.row = 0;
        if let Some(graph) = graph {
            let slot = pinned.or_else(|| ReferenceSlot::preferred(graph.picture, probe.cell?));
            self.slice = slot
                .map(|s| s.slice)
                .or_else(|| probe.cell.map(|c| c.slice_index))
                .or(graph.slice_index)
                .or(Some(0));
            if let Some(slot) = slot
                && let Some(slice) = graph.picture.slices.get(slot.slice)
            {
                self.row = slot.index
                    + if slot.list == 1 {
                        slice.lists[0].len()
                    } else {
                        0
                    };
            }
        } else {
            self.slice = Some(0);
            self.row = probe
                .regions
                .as_ref()
                .and_then(|d| d.slots.iter().position(|s| s.motion.is_some()))
                .unwrap_or(0);
        }
    }

    fn slice<'a>(&self, tab: &'a SessionState, id: FrameId) -> Option<&'a SliceReferences> {
        tab.session.picture_references(id)?.slices.get(self.slice?)
    }

    fn count(&self, tab: &SessionState, id: FrameId, probe: &Probe) -> usize {
        if let Some(slice) = self.slice(tab, id) {
            slice.lists[0].len() + slice.lists[1].len()
        } else {
            probe.regions.as_ref().map_or(0, |d| d.slots.len())
        }
    }

    fn entry<'a>(
        &self,
        tab: &SessionState,
        id: FrameId,
        probe: &'a Probe,
        row: usize,
    ) -> Option<Entry<'a>> {
        if let Some(slice) = self.slice(tab, id) {
            let first = slice.lists[0].len();
            let (list, index) = if row < first {
                (0, row)
            } else {
                (1, row - first)
            };
            let slot = ReferenceSlot {
                slice: self.slice?,
                list,
                index,
            };
            Some(Entry::List(slot, *slice.lists[list].get(index)?))
        } else {
            Some(Entry::Region(probe.regions.as_ref()?.slots.get(row)?))
        }
    }

    pub(super) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        id: FrameId,
        probe: &Probe,
    ) -> Option<AppCommand> {
        use KeyCode::*;
        let last = self.count(tab, id, probe).saturating_sub(1);
        match key {
            Left | Right => {
                let picture = tab.session.picture_references(id)?;
                let step = if key == Left { -1 } else { 1 };
                let next = self.slice?.checked_add_signed(step)?;
                picture.slices.get(next)?;
                self.slice = Some(next);
                self.row = 0;
            }
            Up => self.row = self.row.saturating_sub(1),
            Down => self.row = (self.row + 1).min(last),
            Home => self.row = 0,
            End => self.row = last,
            PageUp => self.row = self.row.saturating_sub(self.page.max(1)),
            PageDown => self.row = (self.row + self.page.max(1)).min(last),
            Enter => {
                return match self.entry(tab, id, probe, self.row)? {
                    Entry::List(slot, target) => Link::Pair(slot, target?).command(tab, id),
                    Entry::Region(slot) => Link::Picture(slot.before?).command(tab, id),
                };
            }
            _ => return None,
        }
        tab.video_focus
            .comparison
            .and_then(VideoComparison::reference)
            .map(|_| AppCommand::SetVideoComparison(None))
    }

    pub(super) fn append(
        &mut self,
        lines: &mut Vec<Line<'static>>,
        height: usize,
        tab: &SessionState,
        id: FrameId,
        probe: &Probe,
        picture: Option<&DecodedPicture>,
    ) {
        let list = tab.session.picture_references(id);
        let count = self.count(tab, id, probe);
        let heading = if let Some(list) = list {
            if list.skipped_rasl() {
                "Candidates · skipped RASL".into()
            } else {
                format!(
                    "Candidates · slice {}/{}",
                    self.slice.unwrap_or_default() + 1,
                    list.slices.len()
                )
            }
        } else if probe.regions.is_some() {
            "Picture slots · pixel use".into()
        } else {
            if lines.len() < height {
                lines.push(Line::styled("No reference list available", DIM));
            }
            return;
        };
        if count == 0 {
            lines.push(Line::styled(heading, ACCENT));
            lines.push(Line::styled("No active slots", DIM));
            return;
        }
        self.row = self.row.min(count - 1);
        let usage = picture
            .filter(|p| matches!(&*p.state, DecodeState::Ready(_)))
            .and_then(|p| p.reference_usage.as_deref());
        // Keep the cursor and its action reachable on a small terminal.
        let reserve = if height >= 10 { 5 } else { 3 };
        lines.truncate(height.saturating_sub(reserve));
        if height >= 2 {
            lines.push(Line::styled(heading, ACCENT));
        }
        if list.is_some() && lines.len() + 3 < height {
            lines.push(Line::styled("Slot  #   pixel   slice px", DIM));
        }
        self.page = height.saturating_sub(lines.len() + 1).max(1);
        let first = self
            .row
            .saturating_sub(self.page / 2)
            .min(count.saturating_sub(self.page));
        let mut action = String::new();
        for row in first..(first + self.page).min(count) {
            let selected = row == self.row;
            let Some(entry) = self.entry(tab, id, probe, row) else {
                break;
            };
            let (label, missing) = match entry {
                Entry::List(slot, target) => {
                    let prefix = format!("L{}[{}]", slot.list, slot.index);
                    let Some(target) = target else {
                        lines.push(Line::styled(
                            format!("{prefix}  missing"),
                            if selected {
                                WARNING.patch(SELECTED)
                            } else {
                                WARNING
                            },
                        ));
                        continue;
                    };
                    let here = match slot.observed(probe.cell) {
                        Some(true) => "used",
                        Some(false) => "no",
                        None => "?",
                    };
                    let fraction = usage
                        .and_then(|u| u.slot(slot.slice, slot.list, slot.index))
                        .map_or_else(|| "?".into(), |c| format!("{}/{}", c.used, c.total));
                    if selected {
                        let armed =
                            tab.video_focus.comparison == Some(VideoComparison::Reference(slot));
                        action = if armed {
                            format!("Enter follow #{0}", target.0)
                        } else {
                            "Enter select".into()
                        };
                        if let Some(mv) = probe.cell.and_then(|c| slot.motion(c)) {
                            let [dx, dy] = mv.display_delta();
                            action += &format!(" · MV ({dx},{dy})/4");
                        }
                    }
                    (format!("{prefix} #{}  {here}  {fraction}", target.0), false)
                }
                Entry::Region(slot) => {
                    let target = slot
                        .before
                        .map_or_else(|| "empty".into(), |p| format!("P{}", p.0));
                    let used = slot.motion.map_or_else(
                        || "—".into(),
                        |m| format!("used ({},{})/{}", m.delta[0], m.delta[1], m.denominator),
                    );
                    if selected && slot.before.is_some() {
                        action = format!("Enter follow {target}");
                    }
                    (
                        format!("{} {target}  {used}", clean(&slot.name)),
                        slot.before.is_none(),
                    )
                }
            };
            let style = if selected {
                SELECTED
            } else if missing {
                DIM
            } else {
                Default::default()
            };
            lines.push(Line::styled(label, style));
        }
        if !action.is_empty() {
            lines.push(Line::styled(action, ACCENT));
        }
    }
}
