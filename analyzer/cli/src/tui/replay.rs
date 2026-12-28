//! One read-only request drives both the shell display and the v1 plan.
//! Only the former binds an input. Neither path executes a command.
use std::path::Path;

use clap::Parser;
use serde_json::{Map, Value, json};

use analyzer_app::{AudioPlot, SessionState, StageDataKind};
use analyzer_core::{
    AnalysisEntity, EntityAnchor as Anchor, ExportCapability, FieldRegistry, FieldValue,
    FilterExpr, FilterMode, FrameId, SessionOrigin,
    presentation::{ActionKind, PictureOutput},
};
use analyzer_playback::reconstruction::Component;
use analyzer_tui::{AnalysisView, Recipe, Replay};

use crate::{Cli, Command};

mod syntax;
#[cfg(test)]
mod tests;

type Result<T> = std::result::Result<T, &'static str>;

pub(super) fn recipe(input: Replay<'_>) -> Result<Recipe> {
    let args = source(&input)?;
    let step = selection(&input)?;
    let run = format!("yams-probe run {} --plan query.json", shell_words(&args));
    let argv = step.arguments(args)?;
    let mut query = step.options;
    query.insert("id".into(), "selection".into());
    query.insert("command".into(), step.operation.into());
    Ok(Recipe {
        command: shell_words(&argv),
        plan: Some(json!({"version":1, "queries":[query]}).to_string()),
        run: Some(run),
        note: step.note.map(str::to_owned),
    })
}

struct Step {
    operation: &'static str,
    options: Map<String, Value>,
    note: Option<&'static str>,
}

impl Step {
    fn new(operation: &'static str) -> Self {
        Self {
            operation,
            options: Map::new(),
            note: None,
        }
    }

    fn arg(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.options.insert(key.into(), value.into());
        self
    }

    // Unfiltered entity queries iterate the index in dense ID order.
    fn row(operation: &'static str, id: u32) -> Self {
        Self::new(operation).arg("cursor", id).arg("limit", 1)
    }

    fn note(mut self, text: &'static str) -> Self {
        self.note = Some(text);
        self
    }

    fn arguments(&self, input: Vec<String>) -> Result<Vec<String>> {
        let mut args = vec!["yams-probe".into()];
        if self.operation == "extract.plan" {
            args.extend(["extract".into(), "--dry-run".into()]);
        } else {
            args.extend(self.operation.split('.').map(str::to_owned));
        }
        args.extend(input);
        for (key, value) in &self.options {
            let flag = format!("--{}", key.replace('_', "-"));
            let value = match value {
                Value::Bool(true) => {
                    args.push(flag);
                    continue;
                }
                Value::Number(n) => n.to_string(),
                Value::String(s) if displayable(s) => s.clone(),
                _ => return Err("This option cannot be shown safely"),
            };
            if value.starts_with('-') {
                args.push(format!("{flag}={value}"));
            } else {
                args.extend([flag, value]);
            }
        }
        args.extend(["--format".into(), "json".into()]);
        // Fail closed if the CLI grammar, selection validation or feature
        // matrix changes. Parsing here performs no I/O or media work.
        let invalid = "The current selection has no equivalent CLI request";
        let cli = Cli::try_parse_from(&args).map_err(|_| invalid)?;
        match cli.command {
            Command::Info { .. } => Ok(()),
            Command::Query(query) => query.prepare().map(|_| ()),
            Command::Inspect { request, .. } => request.validate(),
            Command::Video { request, .. } if request.output.is_none() => request.validate(),
            Command::Audio { request, .. } if request.output.is_none() => request.validate(),
            Command::Extract { request, .. } if request.dry_run && request.output.is_none() => {
                request.validate()
            }
            _ => return Err(invalid),
        }
        .map_err(|_| invalid)?;
        Ok(args)
    }
}

fn displayable(text: &str) -> bool {
    !text.is_empty() && !text.contains("://") && !text.chars().any(|c| {
        c.is_control() || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    })
}

fn local_path(path: &Path) -> Result<String> {
    let text = analyzer_tui::display_local_path(path)?;
    Ok(if text.starts_with('-') {
        format!("./{text}")
    } else {
        text.to_owned()
    })
}

fn source(input: &Replay<'_>) -> Result<Vec<String>> {
    let tab = input.tab;
    if tab.live.is_live || tab.session.origin == SessionOrigin::LiveTransport {
        return Err("Replay requires a saved recording");
    }
    if tab.coverage.is_some() {
        return Err("Replay requires a fully indexed recording");
    }
    if input.demo {
        if tab.source_path.is_some() || input.init.is_some() {
            return Err("Demo replay cannot bind another input");
        }
        return Ok(vec!["--demo".into()]);
    }
    let path = tab
        .source_path
        .as_deref()
        .ok_or("No local recording path")?;
    let mut args = vec![local_path(path)?];
    if let Some(init) = input.init {
        args.extend(["--init".into(), local_path(init)?]);
    }
    Ok(args)
}

fn shell_words(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_./,:+-".contains(&c))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn selection(input: &Replay<'_>) -> Result<Step> {
    let tab = input.tab;
    if let Some((first, last)) = tab.frame_range() {
        return if tab.session.export_capability() != ExportCapability::Unavailable {
            Ok(Step::new("extract.plan").arg("start", first).arg("end", last)
                .note("Read-only export preview. The planner may include an earlier random access point."))
        } else {
            let end = u32::try_from(last)
                .map_err(|_| "Record range is too large")?
                .checked_add(1)
                .ok_or("Record range is too large")?;
            Ok(Step::new("query.records")
                .arg("records", format!("{first}..{end}"))
                .note("No exporter for this input. Lists records in the marked interval."))
        };
    }
    match tab.analysis_view {
        AnalysisView::Bitstream => return syntax::inspect(input),
        AnalysisView::Video => return video(input),
        AnalysisView::Audio => return audio(input),
        AnalysisView::Overview | AnalysisView::Timing => {}
    }
    match tab.selection.anchor {
        Anchor::Issue(id) => return Ok(Step::row("query.issues", id.0)),
        Anchor::Packet(id) => return Ok(Step::row("query.packets", id.0)),
        Anchor::Transport(id) => return Ok(Step::row("query.transport", id.0)),
        Anchor::Signaling(id) => return Ok(Step::row("query.signaling", id.0)),
        Anchor::TrackConfig(_)
        | Anchor::ContainerHeader
        | Anchor::SourceBytes(_)
        | Anchor::SubUnit(_) => {
            return syntax::inspect(input);
        }
        Anchor::TrackTime { .. } => return Err("No record at this position in the track"),
        Anchor::Frame(_) => {}
    }
    if tab.filter.filter_error.is_some() {
        return Err("Correct or clear the invalid filter before replaying");
    }
    if tab.filter.has_active_query()
        || !tab.filter.hidden_tracks.is_empty()
        || !tab.filter.quick_filter.is_empty()
    {
        return filtered(tab);
    }
    if tab.analysis_view == AnalysisView::Timing {
        let id = tab.inspected_frame().ok_or("Select a timed record")?;
        Ok(Step::new("query.timing").arg("record", id.0))
    } else {
        Ok(Step::new("info").arg("verbose", true))
    }
}

// String literals in arbitrary syntax fields can be credentials or message
// contents. Only reproduce public enum names and known codec identifiers.
fn public_literals(tab: &SessionState, expr: &FilterExpr) -> bool {
    match expr {
        FilterExpr::And(a, b) | FilterExpr::Or(a, b) => {
            public_literals(tab, a) && public_literals(tab, b)
        }
        FilterExpr::Not(next) => public_literals(tab, next),
        FilterExpr::Cmp {
            field,
            value: FieldValue::Str(value),
            ..
        } => {
            if field == "frame.codec" {
                return tab.session.tracks.iter().any(|t| {
                    t.codec
                        .id()
                        .is_some_and(|id| id.0.as_str().eq_ignore_ascii_case(value))
                });
            }
            FieldRegistry::builtin()
                .descriptors()
                .iter()
                .any(|d| d.key == field.as_str() && d.enum_values.contains(&value.as_str()))
        }
        FilterExpr::Cmp { .. } => true,
    }
}

fn filtered(tab: &SessionState) -> Result<Step> {
    let filter = &tab.filter;
    let mut step = Step::new("query.records");
    if !filter.hidden_tracks.is_empty() {
        let mut tracks = tab
            .session
            .tracks
            .iter()
            .filter(|t| !filter.hidden_tracks.contains(&t.id));
        let track = tracks.next().ok_or("No visible track to replay")?;
        if tracks.next().is_some() {
            return Err("The CLI cannot express this combination of hidden tracks");
        }
        step = step.arg("track", track.id.0);
    }
    if !filter.quick_filter.is_empty() {
        return Err("Use an explicit filter expression for replay");
    }
    if let Some(expr) = &filter.compiled_expr {
        if !public_literals(tab, expr) {
            return Err("This filter contains a private or unrecognized string literal");
        }
        step = step.arg("where", filter.filter_input.clone());
        if filter.filter_mode == FilterMode::Highlight {
            step = step.note("Lists matching records only. The TUI also shows dimmed non-matches.");
        }
    }
    Ok(step)
}

fn indexed(id: FrameId) -> Step {
    Step::new("query.records")
        .arg("record", id.0)
        .note("Deep analysis is unavailable. This reports the indexed record only.")
}

fn video(input: &Replay<'_>) -> Result<Step> {
    let tab = input.tab;
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return Err("Select a video picture before replaying");
    };
    let no_decoder = tab
        .session
        .frame(frame_id)
        .and_then(|frame| tab.session.track_capabilities(frame.track_id))
        .is_some_and(|caps| {
            matches!(
                caps.reason,
                Some(analyzer_core::TrackCapabilityReason::NoPreviewDecoder { .. })
            )
        });
    if !input.deep && !no_decoder {
        return Ok(indexed(frame_id));
    }
    let step = match input.pixel {
        Some((x, y)) => Step::new("video.pixel").arg("xy", format!("{x},{y}")).arg(
            "component",
            match input.component {
                Component::Y => "y",
                Component::Cb => "cb",
                Component::Cr => "cr",
            },
        ),
        None => Step::new("video.frame"),
    };
    let graph = tab.session.presentation();
    let entity = tab
        .selection
        .analysis
        .filter(|key| key.source == tab.session.source_id && key.revision == tab.session.revision)
        .map(|key| key.entity);
    let stale = "Stale video selection";
    let explicit = match entity {
        Some(AnalysisEntity::Picture(id)) => Some(graph.picture(id).ok_or(stale)?.producer),
        Some(AnalysisEntity::Display(id)) => Some(graph.display(id).ok_or(stale)?.trigger),
        Some(AnalysisEntity::Action(id)) => Some(id),
        _ => tab.decode_action,
    };
    let Some(action) = explicit else {
        if no_decoder {
            return Ok(Step::new("query.records")
                .arg("record", frame_id.0)
                .note("No preview decoder is available. Replays the indexed record."));
        }
        return Ok(step.arg("record", frame_id.0));
    };
    let target = graph
        .action(action)
        .filter(|a| a.record == frame_id)
        .ok_or(stale)?;
    // A trigger can present several pictures. Its primary display is only
    // the default when the user did not select a specific occurrence.
    let display = match entity {
        Some(AnalysisEntity::Display(id)) => Some(id),
        _ => target.display,
    };
    if let Some(display) = display {
        if graph.display(display).ok_or(stale)?.target.is_err() {
            return Ok(Step::row("query.displays", display.0)
                .note("No resolved picture. Replays the indexed display event."));
        }
        if no_decoder {
            let query = if let Some(AnalysisEntity::Picture(id)) = entity {
                Step::row("query.pictures", id.0)
            } else {
                Step::row("query.displays", display.0)
            };
            return Ok(
                query.note("No preview decoder is available. Replays the selected index entry.")
            );
        }
        return Ok(if let Some(AnalysisEntity::Picture(id)) = entity {
            step.arg("picture", id.0)
        } else {
            step.arg("display", display.0)
        });
    }
    if let ActionKind::Reconstruct(picture) = target.kind {
        let note = match graph.picture(picture).ok_or(stale)?.output {
            PictureOutput::Hidden => {
                "This picture is hidden. Replays its reconstruction index without a preview."
            }
            PictureOutput::Implicit if graph.first_display_for_picture(picture).is_some() => {
                "Implicit output is indexed. Replays the selected picture without a preview."
            }
            PictureOutput::Implicit => {
                "Implicit output. No display event has been confirmed for this picture."
            }
            PictureOutput::Immediate | PictureOutput::Unknown => {
                "No display event has been confirmed for this picture."
            }
        };
        return Ok(Step::row("query.pictures", picture.0).note(note));
    }
    if let ActionKind::ShowExisting { .. } = target.kind {
        // The request names a slot, but neither the referenced picture nor
        // an actual display is known. Select the request's own physical OBU.
        let unit = target.units.first().ok_or(stale)?;
        let index = tab
            .session
            .frame(frame_id)
            .and_then(|frame| frame.sub_units.iter().position(|id| id == unit))
            .ok_or(stale)?;
        return Ok(Step::new("query.units")
            .arg("record", frame_id.0)
            .arg("cursor", index)
            .arg("limit", 1)
            .note("The reference is unconfirmed. Replays the indexed display request."));
    }
    Err("This decode action has no picture or display selector")
}

fn audio(input: &Replay<'_>) -> Result<Step> {
    let tab = input.tab;
    let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
        return Err("Select an audio access unit before replaying");
    };
    if !input.deep {
        return Ok(indexed(frame_id));
    }
    let Some(cursor) = input.audio else {
        return Ok(Step::new("query.records")
            .arg("record", frame_id.0)
            .note("No matching audio decode is ready. Replays the indexed record only."));
    };
    // The terminal plots a single decoded access unit. The CLI waveform
    // and spectrogram operate on a time window and use different indices.
    let step = if tab.audio_focus.plot == AudioPlot::Spectrum {
        let spectrum = Step::new("audio.spectrum");
        match cursor.bin {
            Some(bin) => spectrum.arg("cursor", bin).arg("limit", 1),
            None => spectrum.arg("limit", 10_000),
        }
    } else if let Some(index) = cursor.sample {
        Step::new("audio.sample")
            .arg("sample", index)
            .arg("series", true)
    } else {
        Step::new("audio.frame")
            .note("Reports access-unit measurements. The CLI waveform uses a multi-record window.")
    };
    let step = match tab.decode_program {
        Some(analyzer_playback::AudioProgram::Independent(id)) => step.arg("program", id),
        Some(analyzer_playback::AudioProgram::Complete(id)) => {
            step.arg("program", id).arg("with_dependents", true)
        }
        None => step,
    };
    Ok(step
        .arg("record", frame_id.0)
        .arg("channel", cursor.channel))
}
