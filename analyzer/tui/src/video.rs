//! The host supplies the currently accepted decode result. The workspace
//! samples its visible planes and retained observations, never a decoder.
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Wrap},
};

use analyzer_app::{
    AnalysisView, AppCommand, DecodeGen, SessionId, SessionState, StageDataKind, VideoComparison,
    project_reference_graph,
};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_playback::{DecodeState, DecodedVideoFrame, reconstruction::Component};
use analyzer_runtime::decode::DecodedPicture;

use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel};

mod probe;
mod references;
mod replay;
#[cfg(test)]
mod tests;

use probe::Probe;
use references::References;

type Point = (u32, u32);

#[derive(Default)]
pub(crate) struct Video {
    owner: Option<(SessionId, DecodeGen, FrameId)>,
    saved: Option<Point>,
    saved_component: Component,
    point: Option<Point>,
    component: Component,
    probe: Probe,
    references: References,
    replay: replay::Replay,
}

impl Video {
    pub(crate) fn busy(&self) -> bool {
        self.replay.busy()
    }

    pub(crate) fn poll(&mut self, tab: Option<&SessionState>) -> Result<bool, crate::Error> {
        if let Some(tab) = tab {
            self.sync(tab, None);
        }
        self.replay.poll(tab, self.point, self.component)
    }

    pub(crate) fn close(&mut self) -> Result<(), crate::Error> {
        self.replay.close()
    }

    pub(crate) fn point(&self) -> Option<Point> {
        self.point
    }

    pub(crate) fn component(&self) -> Component {
        self.component
    }

    pub(crate) fn commit(&mut self, focus: &mut analyzer_app::VideoFocus) {
        // A mark can be recalled before the next paint, even on the same frame.
        focus.probe = self.point();
        focus.component = self.component();
        self.saved = focus.probe;
        self.saved_component = focus.component;
    }

    pub(crate) fn can_replay(picture: Option<&DecodedPicture>) -> bool {
        picture.is_some_and(|p| {
            matches!(&*p.state, DecodeState::Ready(frame)
                if frame.blocks.as_ref().is_some_and(|map| map.supports_sample_trace()))
        })
    }

    pub(crate) fn locate(
        &mut self,
        tab: &SessionState,
        picture: Option<&DecodedPicture>,
        x: u32,
        y: u32,
    ) -> Result<(), &'static str> {
        self.sync(tab, picture);
        let frame = picture
            .and_then(|p| p.state.frame())
            .filter(|_| self.owner.is_some())
            .ok_or("A decoded picture is required to inspect pixels")?;
        if x >= frame.width() || y >= frame.height() {
            return Err("Pixel is outside the visible picture");
        }
        self.point = Some((x, y));
        self.replay.reconcile(Some(tab), self.point, self.component);
        Ok(())
    }

    fn sync(&mut self, tab: &SessionState, picture: Option<&DecodedPicture>) {
        let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
            self.owner = None;
            self.point = None;
            self.probe = Probe::default();
            self.replay.reconcile(None, None, self.component);
            return;
        };
        let owner = Some((tab.id, tab.decode_gen, frame_id));
        if self.owner != owner || self.saved_component != tab.video_focus.component {
            self.component = tab.video_focus.component;
            self.saved_component = self.component;
        }
        if self.owner != owner {
            self.owner = owner;
            self.references = References::default();
            self.probe = Probe::default();
            self.point = tab.video_focus.probe;
        } else if self.saved != tab.video_focus.probe {
            self.point = tab.video_focus.probe;
        }
        self.saved = tab.video_focus.probe;
        let Some(frame) = picture.and_then(|p| p.state.frame()) else {
            // The pending decode can be restoring a marked position.
            return;
        };
        if frame.layout().sampling(self.component).is_none() {
            self.component = Component::Y;
        }
        if self
            .point
            .is_none_or(|(x, y)| x >= frame.width() || y >= frame.height())
        {
            self.point = (frame.width() > 0 && frame.height() > 0)
                .then_some((frame.width() / 2, frame.height() / 2));
        }
    }

    fn inspect(&mut self, tab: &SessionState, picture: Option<&DecodedPicture>) -> Option<FrameId> {
        self.sync(tab, picture);
        let (_, _, frame_id) = self.owner?;
        self.replay.reconcile(Some(tab), self.point, self.component);
        let changed = self.probe.read(picture, self.point, self.component);
        if changed || self.references.slice.is_none() {
            let graph = tab.video_producer().and_then(|producer| {
                project_reference_graph(&tab.session, producer, &tab.selection.lineage_stack)
            });
            let pinned = tab
                .video_focus
                .comparison
                .and_then(VideoComparison::reference);
            self.references.select(&self.probe, graph.as_ref(), pinned);
        }
        Some(frame_id)
    }

    pub(crate) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        picture: Option<&DecodedPicture>,
        detail: bool,
    ) -> Option<AppCommand> {
        use KeyCode::*;
        let id = self.inspect(tab, picture)?;
        if key == Char('d') && self.replay.visible() {
            self.replay.cycle_depth(tab, picture?);
            return None;
        }
        if key == Char('r') && Self::can_replay(picture) {
            self.replay
                .toggle(tab, picture?, id, self.point?, self.component);
            return None;
        }
        if key == Char('s') {
            if let Some(origin) = self.replay.origin().or(self.probe.origin.as_ref())
                && origin.resolve(&tab.session).is_some()
            {
                return Some(AppCommand::RevealUnitSource(origin.clone()));
            }
            let anchor = self
                .probe
                .unit(tab)
                .map(EntityAnchor::SubUnit)
                .unwrap_or(EntityAnchor::Frame(id));
            return Some(AppCommand::OpenInView {
                view: AnalysisView::Bitstream,
                anchor,
            });
        }
        if detail && key != Char('p') {
            if self.replay.visible() {
                return self.replay.key(key, tab, id);
            }
            return self
                .references
                .key(key, tab, tab.video_producer()?, &self.probe);
        }
        let frame = picture?.state.frame()?;
        let (x, y) = self.point?;
        let step = (frame.height() / 10).max(1);
        self.point = Some(match key {
            Left => (x.saturating_sub(1), y),
            Right => ((x + 1).min(frame.width() - 1), y),
            Up => (x, y.saturating_sub(1)),
            Down => (x, (y + 1).min(frame.height() - 1)),
            Home => (0, y),
            End => (frame.width() - 1, y),
            PageUp => (x, y.saturating_sub(step)),
            PageDown => (x, y.saturating_add(step).min(frame.height() - 1)),
            Char('c') => (frame.width() / 2, frame.height() / 2),
            Char('p') => {
                let components = frame.layout().components();
                let current = components.iter().position(|&c| c == self.component)?;
                self.component = components[(current + 1) % components.len()];
                self.replay.reconcile(Some(tab), self.point, self.component);
                return None;
            }
            _ => return None,
        });
        self.replay.reconcile(Some(tab), self.point, self.component);
        None
    }

    pub(crate) fn render_main(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        picture: Option<&DecodedPicture>,
        focused: bool,
    ) {
        self.sync(tab, picture);
        let StageDataKind::Video { frame_id, ref meta } = tab.stage_data else {
            let area = panel(frame, area, "Video", focused);
            let message = match &tab.stage_data {
                StageDataKind::Audio { .. } => "Audio record · select a video picture",
                StageDataKind::Config { .. } => "Configuration record · no video samples",
                StageDataKind::Empty { .. } => "No picture at this position",
                _ => "No video picture for this selection",
            };
            frame.render_widget(
                Paragraph::new(message).style(DIM).wrap(Wrap { trim: true }),
                area,
            );
            return;
        };
        let mut title = format!(
            "Video #{} · {} · {}",
            frame_id.0, meta.codec, meta.kind_badge
        );
        match tab.decode_selection {
            analyzer_playback::VideoSelection::Display(id) => {
                title.push_str(&format!(" · Display #{}", id.0))
            }
            analyzer_playback::VideoSelection::Picture(id) => {
                title.push_str(&format!(" · Picture #{}", id.0))
            }
            _ => {}
        }
        let mut area = panel(frame, area, &title, focused);
        if area.is_empty() {
            return;
        }
        let Some(picture) = picture else {
            let status = if tab.pending_decode_frame == Some(frame_id) {
                "Decoding picture…".to_owned()
            } else if let Some(error) = tab.decode_summary.as_ref().and_then(|s| s.error.as_ref()) {
                clean(error)
            } else {
                "No decoded picture available".into()
            };
            frame.render_widget(
                Paragraph::new(status).style(DIM).wrap(Wrap { trim: true }),
                area,
            );
            return;
        };
        let image = match &*picture.state {
            DecodeState::Ready(frame) => frame,
            DecodeState::CorruptedBestEffort {
                frame: image,
                reason,
            } => {
                let warning = format!("Damaged · best effort · {}", clean(&reason.to_string()));
                frame.render_widget(Line::styled(warning, WARNING), area);
                area.y += 1;
                area.height -= 1;
                image
            }
            DecodeState::Undecodable {
                missing_prereq,
                nearest_keyframe,
            } => {
                let mut lines = vec![
                    Line::styled("Cannot decode picture", WARNING),
                    Line::from(clean(&missing_prereq.to_string())),
                ];
                if let Some(id) = nearest_keyframe {
                    lines.push(Line::styled(format!("Nearest keyframe #{}", id.0), DIM));
                }
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
                return;
            }
        };
        let Some(point) = self.point else {
            frame.render_widget(Line::styled("Empty picture", WARNING), area);
            return;
        };
        if area.height >= 3
            && let Some(check) = &image.picture_hash
        {
            let style = if check.is_verified() { DIM } else { WARNING };
            frame.render_widget(
                Line::styled(analyzer_app::picture_hash_label(check), style),
                area,
            );
            area.y += 1;
            area.height -= 1;
        }
        if area.height >= 3 {
            let conversion = match (image.matrix(), image.mapping()) {
                (Some(matrix), Some(mapping)) => {
                    format!("{} · {}", matrix.label(), mapping.label())
                }
                _ => "RGB —".to_owned(),
            };
            let meta = format!(
                "{}×{} · {} · {} bit · {conversion}{}",
                image.width(),
                image.height(),
                image.layout().label(),
                image.source_bit_depth(),
                if image.color.conflicting() {
                    " · color tags disagree"
                } else {
                    ""
                }
            );
            frame.render_widget(Line::styled(meta, DIM), area);
            area.y += 1;
            area.height -= 1;
        }
        if area.height >= 2 {
            area.height -= 1;
            let footer = Rect::new(area.x, area.bottom(), area.width, 1);
            let plane = image.component_name(self.component);
            let sample = image
                .component_at(self.component, point.0, point.1)
                .map_or_else(|| "—".into(), |v| v.to_string());
            let text = format!(
                "({},{}) · {plane} {sample} · {} bit",
                point.0,
                point.1,
                image.source_bit_depth()
            );
            frame.render_widget(Line::styled(text, ACCENT), footer);
        }
        draw_plane(frame, area, image, self.component, point);
    }

    pub(crate) fn render_detail(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        picture: Option<&DecodedPicture>,
        focused: bool,
    ) {
        let id = self.inspect(tab, picture);
        let title = match self.point {
            Some((x, y)) if self.replay.visible() => format!("Replay ({x},{y})"),
            Some((x, y)) => format!("Pixel ({x},{y})"),
            None => "Pixel / references".into(),
        };
        let area = panel(frame, area, &title, focused);
        if id.is_none() {
            frame.render_widget(Line::styled("No video selected", DIM), area);
            return;
        }
        if self.replay.visible() {
            self.replay.render(frame, area, tab);
            return;
        }
        let mut lines = self.probe.lines.clone();
        let source = if self
            .replay
            .origin()
            .or(self.probe.origin.as_ref())
            .is_some_and(|o| o.resolve(&tab.session).is_some())
        {
            "s  Source bits"
        } else if self.probe.unit(tab).is_some() {
            "s  Unit syntax"
        } else {
            "s  Record syntax"
        };
        let replay = if Self::can_replay(picture) {
            " · r replay"
        } else {
            ""
        };
        lines.push(Line::styled(format!("{source}{replay}"), DIM));
        if let Some(producer) = tab.video_producer() {
            self.references.append(
                &mut lines,
                area.height as usize,
                tab,
                producer,
                &self.probe,
                picture,
            );
        }
        frame.render_widget(Paragraph::new(lines), area);
    }
}

/// Fit the visible image to approximately 1:2 character cells. Each cell
/// samples four points, so the work depends on terminal size, not frame size.
fn draw_plane(
    frame: &mut Frame<'_>,
    area: Rect,
    image: &DecodedVideoFrame,
    component: Component,
    point: Point,
) {
    if area.is_empty() || image.width() == 0 || image.height() == 0 {
        return;
    }
    let (width, height) = (u64::from(image.width()), u64::from(image.height()));
    let cols = (u64::from(area.height) * 2 * width / height).clamp(1, u64::from(area.width));
    let rows = (cols * height / (2 * width)).clamp(1, u64::from(area.height));
    let left = area.x + (area.width - cols as u16) / 2;
    let top = area.y + (area.height - rows as u16) / 2;
    let cursor = (
        u64::from(point.0) * cols / width,
        u64::from(point.1) * rows / height,
    );
    const RAMP: &[u8] = b" .:-=+*#%@";
    for row in 0..rows {
        let mut line = String::with_capacity(cols as usize);
        for col in 0..cols {
            let mut sum = 0;
            let mut count = 0;
            for dy in [1, 3] {
                for dx in [1, 3] {
                    let x = ((4 * col + dx) * width / (4 * cols)) as u32;
                    let y = ((4 * row + dy) * height / (4 * rows)) as u32;
                    if let Some(v) = image.component_at(component, x, y) {
                        sum += usize::from(v);
                        count += 1;
                    }
                }
            }
            line.push(if count == 0 {
                '?'
            } else {
                RAMP[sum * RAMP.len() / (count << image.source_bit_depth())] as char
            });
        }
        frame.render_widget(
            Line::from(line),
            Rect::new(left, top + row as u16, cols as u16, 1),
        );
    }
    let marker = Rect::new(left + cursor.0 as u16, top + cursor.1 as u16, 1, 1);
    frame.render_widget(Line::styled("+", SELECTED), marker);
}
