//! Project just the requested sample and the actionable prediction rows on
//! the worker. Decoder cursors, complete matrices and planes stay out of the UI.
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::Line, widgets::Paragraph};

use analyzer_app::{AppCommand, DecisionLink, SessionState, VideoComparison, project_prediction};
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::{
    DecodeState,
    dependencies::{DependencyError, InputKind, Observation, Stage},
    prediction::{PredictionTrace, TracePoint, UnitOrigin},
    reconstruction::Component,
    regions::{AlphaDelta, AlphaRunEvidence, SampleEvidence, SampleRows},
};

use super::super::{probe, references::Link};
use super::{Outcome, Request};
use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean};

#[derive(Default)]
pub(super) struct Report {
    pub(super) origin: Option<UnitOrigin>,
    rows: Vec<(Line<'static>, Option<Link>)>,
    cursor: usize,
    page: usize,
    horizontal: u16,
}

pub(super) fn read(request: Request, cancelled: impl Fn() -> bool) -> Outcome {
    if cancelled() {
        return Err("Sample request cancelled".into());
    }
    let Request {
        target,
        session,
        picture,
    } = request;
    let DecodeState::Ready(frame) = &*picture.state else {
        return Err("An undamaged picture is required".into());
    };
    let point = target.point;
    let component = target.component;
    let trace_point = TracePoint {
        visible: point,
        component,
    };
    let (cx, cy) = frame
        .layout()
        .point(component, point)
        .ok_or("Component unavailable")?;
    let map = frame
        .blocks
        .as_ref()
        .ok_or("No captured block observations")?;
    let mut report = Report::default();
    report.add(
        format!(
            "{} ({cx},{cy}) · #{}",
            frame.component_name(component),
            target.frame.0
        ),
        ACCENT,
    );
    if let Some(region) = map.regions() {
        let trace = picture.probe_region(&session, point, component, target.depth, cancelled)?;
        report.origin = region.origin(trace_point);
        if region.dependency_source().is_some() {
            report.add(
                format!("Trace depth {} · d change depth", target.depth),
                DIM,
            );
        }
        if let Some(graph) = trace.graph {
            match graph {
                Ok(graph) => {
                    let projection = analyzer_app::project_region_dependencies(&graph);
                    for message in projection.notices {
                        report.add(message, WARNING);
                    }
                    for step in projection.steps {
                        report.link(
                            format!("P{} · {} · {}", step.picture.0, step.sample, step.detail),
                            Link::Picture(step.picture),
                        );
                    }
                }
                Err(error) => report.add(clean(&error.to_string()), WARNING),
            }
        }
        if let Some(result) = trace.alpha {
            match result {
                Ok(run) => report.alpha(run),
                Err(error) => report.add(format!("Alpha · {}", clean(&error.to_string())), WARNING),
            }
        }
        report.region(&trace.sample, frame.source_bit_depth());
    } else {
        let trace = picture.trace_prediction(&session, trace_point, cancelled)?;
        if trace.frame != target.frame || trace.visible != point || trace.source_id != target.source
        {
            return Err("Replay returned a different picture or position".into());
        }
        report.origin = trace.origin.clone();
        report.prediction(&session, &trace, component);
    }
    if let Some(origin) = report
        .origin
        .as_ref()
        .filter(|o| o.resolve(&session).is_some())
    {
        report.add(
            format!(
                "s  Unit #{} · bits {}..{}",
                origin.unit.0, origin.bits.start, origin.bits.end
            ),
            ACCENT,
        );
    }
    Ok(report)
}

impl Report {
    fn add(&mut self, text: String, style: Style) {
        self.rows.push((Line::styled(clean(&text), style), None));
    }

    fn link(&mut self, label: String, target: Link) {
        self.rows.push((
            Line::styled(format!("↗ {}", clean(&label)), ACCENT),
            Some(target),
        ));
    }

    fn alpha(&mut self, run: AlphaRunEvidence) {
        let grid = match run.rows {
            SampleRows::Frame => "frame",
            SampleRows::TopField => "top field",
            SampleRows::BottomField => "bottom field",
        };
        let (x, y) = run.field_point;
        let delta = match run.difference {
            AlphaDelta::Signed(v) => format!("signed {v:+}"),
            AlphaDelta::Modulo(v) => format!("modulo +{v}"),
        };
        self.add(
            format!(
                "Alpha {}b · {} · {grid} ({x},{y}) · slice #{}",
                run.sample.bit_depth, run.sample.value, run.slice
            ),
            ACCENT,
        );
        self.add(
            format!(
                "Run #{} · start {} · index {} · length {}",
                run.entry,
                run.run.start,
                run.index_in_run(),
                run.run.len()
            ),
            DIM,
        );
        self.link(
            format!(
                "Base {} · {delta} · bits {}..{}",
                run.base_value(),
                run.difference_origin.bits.start,
                run.difference_origin.bits.end
            ),
            Link::Syntax(run.difference_origin),
        );
        self.link(
            format!(
                "Run length · bits {}..{}",
                run.run_origin.bits.start, run.run_origin.bits.end
            ),
            Link::Syntax(run.run_origin),
        );
    }

    fn region(&mut self, sample: &SampleEvidence, depth: u8) {
        let mut lines = Vec::new();
        probe::native(&mut lines, sample, depth);
        self.rows.extend(lines.into_iter().map(|line| (line, None)));
        let block = sample.block.rect;
        self.add(
            format!(
                "Block {}×{} at ({},{})",
                block.width, block.height, block.x, block.y
            ),
            DIM,
        );
        for (name, value) in &sample.fields {
            self.add(format!("{name}  {value}"), Style::new());
        }
        for input in &sample.inputs {
            let prediction = input
                .prediction
                .map_or_else(|| "—".into(), |v| v.to_string());
            let label = format!(
                "{:?} · pred {prediction} · {} reads",
                input.component,
                input.reads.len()
            );
            if let Some(id) = input.picture {
                self.link(format!("P{} · {label}", id.0), Link::Picture(id));
            } else {
                self.add(label, Style::new());
            }
            if let Some(mv) = input.motion {
                self.add(
                    format!("MV ({},{})/{}", mv.delta[0], mv.delta[1], mv.denominator),
                    DIM,
                );
            }
            for read in input.reads.iter().take(3) {
                self.add(
                    format!("  ({},{}) = {}", read.at.0, read.at.1, read.value),
                    DIM,
                );
            }
            if input.reads.len() > 3 {
                self.add(format!("  … {} more reads", input.reads.len() - 3), DIM);
            }
            if !input.defaults.is_empty() {
                self.add(format!("{} substituted inputs", input.defaults.len()), DIM);
            }
        }
    }

    fn prediction(
        &mut self,
        session: &AnalysisSession,
        trace: &PredictionTrace,
        component: Component,
    ) {
        // A missing filter window cannot erase verified pre-filter samples,
        // and a bad component cannot erase the block's prediction decisions.
        let at = |stage| Observation::from_trace(session, trace, component, stage, 0);
        let sample = match at(Stage::Output) {
            Err(error @ DependencyError::Filters { .. }) => {
                self.add(format!("Output unavailable · {error}"), WARNING);
                at(Stage::PreFilter)
            }
            result => result,
        };
        match sample {
            Ok(sample) => self.observation(&sample),
            Err(error) => self.add(format!("Sample unavailable · {error}"), WARNING),
        }
        let Some(report) = project_prediction(session, trace) else {
            self.add("Prediction decisions unavailable".into(), WARNING);
            return;
        };
        self.add(report.title, ACCENT);
        self.add(report.coding_unit, Style::new());
        self.add(report.partition, DIM);
        for group in report.motion.into_iter().chain(report.groups) {
            self.add(group.title, ACCENT);
            for row in group.rows {
                let label = format!("{}  {}", row.label, row.value);
                match row.link {
                    Some(DecisionLink::Pair(slot, id)) => {
                        self.link(format!("#{} · {label}", id.0), Link::Pair(slot, id))
                    }
                    Some(DecisionLink::Collocated(id)) => self.link(
                        format!("Colocated #{} · {label}", id.0),
                        Link::Collocated(id),
                    ),
                    None if row.selected => self.add(format!("* {label}"), ACCENT),
                    None => self.add(label, Style::new()),
                }
            }
        }
    }

    fn observation(&mut self, sample: &Observation) {
        let (x, y) = sample.address.at;
        self.add(
            format!("Native {}b · coded ({x},{y})", sample.bit_depth),
            ACCENT,
        );
        let pred = sample
            .predictor
            .map_or_else(|| "—".into(), |v| v.to_string());
        let residual = sample
            .residual
            .map_or_else(|| "—".into(), |v| format!("{v:+}"));
        self.add(format!("Pred {pred} · residual {residual}"), Style::new());
        self.add(format!("Pre-filter {}", sample.pre_filter), Style::new());
        if sample.address.stage == Stage::Output {
            self.add(format!("Output {}", sample.value), ACCENT);
        }
        if let Some(issue) = sample.issue {
            self.add(format!("Incomplete inputs · {issue}"), WARNING);
        }
        for op in &sample.operations {
            let label = match op.kind {
                InputKind::Inter {
                    list, slot, frame, ..
                } => format!("L{list}[{slot}] #{}", frame.0),
                InputKind::Intra { mode, .. } => format!("Intra {mode}"),
                InputKind::Deblock { before, after, .. } => format!("Deblock {before}→{after}"),
                InputKind::Sao { before, after, .. } => format!("SAO {before}→{after}"),
            };
            self.add(format!("{label} · {} reads", op.edges.len()), DIM);
        }
    }

    pub(super) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        frame: FrameId,
    ) -> Option<AppCommand> {
        use KeyCode::*;
        let last = self.rows.len().checked_sub(1)?;
        match key {
            Up => self.cursor = self.cursor.saturating_sub(1),
            Down => self.cursor = (self.cursor + 1).min(last),
            PageUp => self.cursor = self.cursor.saturating_sub(self.page.max(1)),
            PageDown => self.cursor = (self.cursor + self.page.max(1)).min(last),
            Home => self.cursor = 0,
            End => self.cursor = last,
            Left => self.horizontal = self.horizontal.saturating_sub(8),
            Right => self.horizontal = self.horizontal.saturating_add(8),
            Enter => return self.rows.get(self.cursor)?.1.clone()?.command(tab, frame),
            _ => return None,
        }
        None
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, tab: &SessionState) {
        if area.is_empty() {
            return;
        }
        self.page = area.height.saturating_sub(1).max(1) as usize;
        let first = self
            .cursor
            .saturating_sub(self.page / 2)
            .min(self.rows.len().saturating_sub(self.page));
        let mut lines = self
            .rows
            .iter()
            .skip(first)
            .take(self.page)
            .map(|(line, _)| line.clone())
            .collect::<Vec<_>>();
        if let Some(selected) = lines.get_mut(self.cursor - first) {
            selected.style = selected.style.patch(SELECTED);
        }
        let width = lines.iter().map(Line::width).max().unwrap_or(0);
        self.horizontal = self
            .horizontal
            .min(width.saturating_sub(area.width as usize) as u16);
        frame.render_widget(Paragraph::new(lines).scroll((0, self.horizontal)), area);
        if area.height > 1 {
            let action = match self.rows[self.cursor].1.as_ref() {
                None => "r refs · s syntax",
                Some(Link::Pair(slot, _))
                    if tab.video_focus.comparison != Some(VideoComparison::Reference(*slot)) =>
                {
                    "Enter select"
                }
                Some(_) => "Enter follow",
            };
            let msg = format!("{}/{} · {action}", self.cursor + 1, self.rows.len());
            frame.render_widget(
                Line::styled(msg, DIM),
                Rect::new(area.x, area.bottom() - 1, area.width, 1),
            );
        }
    }
}
