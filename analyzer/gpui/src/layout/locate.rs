//! One preview/commit path for the toolbar, shortcuts, and command palette.
//! The dialog never mutates a tab until a destination has been confirmed.
use std::cell::Cell;

use analyzer_app::{AppCommand, Location, SessionId, SessionState, TimeMatch};
use analyzer_core::FrameId;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{
    components::{readout, segmented},
    design::colors,
    stores::AppServices,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Record,
    Time,
    Byte,
    Field,
}

impl Kind {
    fn hint(self, tab: &SessionState) -> String {
        match self {
            Self::Record if tab.session.frames.is_empty() => {
                "This source has no media records.".into()
            }
            Self::Record => format!(
                "Record number · #0 – #{} · Include or omit #",
                tab.session.frames.len() - 1
            ),
            Self::Time => "Presentation time · 132 ms, 5.083s, 01:24 or 00:01:24.500".into(),
            Self::Byte => {
                let bytes = tab.navigation_bytes();
                if bytes.source.is_empty() {
                    return "No recorded bytes here".into();
                }
                format!(
                    "{} · 0x0 – 0x{:X} · Hex with 0x or decimal",
                    bytes.domain.label(),
                    bytes.source.len() - 1
                )
            }
            Self::Field => "Field name or dotted path in the current syntax tree".into(),
        }
    }
}

pub(super) fn clock(ms: i64) -> String {
    let sign = if ms < 0 { "−" } else { "" };
    let time = ms.unsigned_abs();
    let hours = time / 3_600_000;
    let prefix = if hours > 0 {
        format!("{hours:02}:")
    } else {
        String::new()
    };
    format!(
        "{sign}{prefix}{:02}:{:02}.{:03}",
        time / 60_000 % 60,
        time / 1000 % 60,
        time % 1000
    )
}

fn decimal(s: &str) -> Option<i64> {
    s.as_bytes()
        .iter()
        .all(u8::is_ascii_digit)
        .then(|| s.parse().ok())?
}

/// Bare integers mean milliseconds, like the PTS column. Parse components
/// exactly instead of rounding a floating-point timestamp.
fn parse_time(input: &str) -> Option<i64> {
    let input = input.trim();
    let magnitude = input.strip_prefix('-').unwrap_or(input);
    let sign = if magnitude.len() == input.len() {
        1
    } else {
        -1
    };
    if let Some(value) = magnitude.strip_suffix("ms") {
        return decimal(value.trim_end())?.checked_mul(sign);
    }
    let seconds = magnitude.strip_suffix('s');
    if seconds.is_none() && !magnitude.contains([':', '.']) {
        return decimal(magnitude)?.checked_mul(sign);
    }
    let s = seconds.unwrap_or(magnitude).trim_end();
    let (s, ms) = if let Some((whole, frac)) = s.split_once('.') {
        if !(1..=3).contains(&frac.len()) {
            return None;
        }
        (whole, decimal(frac)? * 10_i64.pow(3 - frac.len() as u32))
    } else {
        (s, 0)
    };
    let mut parts = s.rsplit(':');
    let secs = decimal(parts.next()?)?;
    let mins = parts.next();
    if mins.is_some() && secs >= 60 {
        return None;
    }
    let minutes = match mins {
        Some(v) => decimal(v)?,
        None => 0,
    };
    let hours = match parts.next() {
        Some(v) if minutes < 60 => decimal(v)?,
        Some(_) => return None,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    hours
        .checked_mul(60)?
        .checked_add(minutes)?
        .checked_mul(60)?
        .checked_add(secs)?
        .checked_mul(1000)?
        .checked_add(ms)?
        .checked_mul(sign)
}

struct Destination {
    label: String,
    location: Location,
    waiting: bool,
}

fn preview(tab: &SessionState, kind: Kind, raw: &str) -> Result<Vec<Destination>, &'static str> {
    let input = raw.trim();
    if input.is_empty() {
        return Ok(vec![]);
    }
    let describe = |id: FrameId| {
        let f = tab.session.frame(id).ok_or("Record is not available")?;
        let time = tab
            .session
            .frame_time(id)
            .map(|time| format!(" · PTS {}", analyzer_app::format_micros(time.micros())))
            .unwrap_or_default();
        let visibility = if tab.frame_visible(id) {
            ""
        } else {
            " · Hidden by filter"
        };
        Ok::<_, &'static str>(format!(
            "#{} · {} · Track {}{time}{visibility}",
            f.index,
            f.kind.filter_name(),
            f.track_id.0
        ))
    };
    let (location, label) = match kind {
        Kind::Record => {
            let number = input.strip_prefix('#').unwrap_or(input).trim_start();
            let index = decimal(number)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("Enter a whole record number")?;
            let id = tab
                .session
                .frames
                .get(index)
                .ok_or("Outside the available record range")?
                .id;
            (Location::Record(id), describe(id)?)
        }
        Kind::Time => {
            let time = parse_time(input).ok_or("Enter a time such as 132 ms, 5.083s or 01:24")?;
            let target = tab
                .time_target(time)
                .ok_or("No media clock on this track. Choose a record instead.")?;
            let location = Location::Time(target);
            let desc = match tab.resolve_time(target) {
                TimeMatch::Nearest(id) => {
                    let hint = if tab
                        .session
                        .frame(id)
                        .is_some_and(|f| f.kind == analyzer_core::FrameKind::Audio)
                    {
                        "Covering samples"
                    } else {
                        "Nearest"
                    };
                    format!("{hint} · {}", describe(id)?)
                }
                TimeMatch::Gap => format!(
                    "Audio gap at {} · Show adjacent frames",
                    clock(target.pts_ms)
                ),
                TimeMatch::NoClock => return Err("Presentation time is unavailable"),
                TimeMatch::Outside => return Err("Outside this track’s indexed presentation time"),
                TimeMatch::Indexing => {
                    return Ok(vec![Destination {
                        location,
                        label: format!(
                            "Notify at {} · Track {} · Keep current selection",
                            clock(time),
                            target.track.0
                        ),
                        waiting: true,
                    }]);
                }
            };
            (location, desc)
        }
        Kind::Byte => {
            let offset = if let Some(h) = input
                .strip_prefix("0x")
                .or_else(|| input.strip_prefix("0X"))
            {
                usize::from_str_radix(h, 16).ok()
            } else {
                decimal(input).and_then(|n| usize::try_from(n).ok())
            }
            .ok_or("Enter a decimal offset or 0x followed by hex digits")?;
            let location = tab
                .byte_location(offset)
                .ok_or("No indexed byte at that address in this stream")?;
            let bytes = tab.navigation_bytes();
            let value = bytes
                .source
                .slice(offset..offset + 1)
                .map_err(|_| "Byte unavailable")?[0];
            (
                location,
                format!(
                    "{} · 0x{offset:X} · {offset} B from start · Value 0x{value:02X}",
                    bytes.domain.label()
                ),
            )
        }
        Kind::Field => {
            let view = tab
                .inspect_view
                .as_ref()
                .ok_or("Select a record with syntax data")?;
            let pattern = input.to_lowercase();
            let root = view.tree.root().map(|node| node.name()).unwrap_or("");
            let root_prefix = format!("{}.", root.to_lowercase());
            let pattern = pattern.strip_prefix(&root_prefix).unwrap_or(&pattern);
            if pattern.is_empty() {
                return Err("Add a field after the dot");
            }
            let suffix = format!(".{pattern}");
            let dotted = pattern.contains('.');
            let mut choices = Vec::new();
            // Keep the six best destinations. An exact match late in a large
            // tree must still precede partial matches near the root.
            for node in &view.tree.nodes {
                if !dotted && !node.display_name().to_lowercase().contains(pattern) {
                    continue;
                }
                let path = view.tree.node_path(node.id);
                let label = if path.is_empty() {
                    root.to_owned()
                } else {
                    path
                };
                let normalized = label.to_lowercase();
                let rank = if normalized == pattern {
                    0
                } else if normalized.ends_with(&suffix) {
                    1
                } else if normalized.contains(pattern) {
                    2
                } else {
                    continue;
                };
                let pos = choices.partition_point(|(r, _)| *r <= rank);
                if pos < 6 {
                    choices.insert(
                        pos,
                        (
                            rank,
                            Destination {
                                label,
                                location: Location::Field {
                                    target: view.target,
                                    id: node.id,
                                },
                                waiting: false,
                            },
                        ),
                    );
                    choices.truncate(6);
                }
            }
            if choices.is_empty() {
                return Err("No match in this tree. Expand a packet to search its fields.");
            }
            return Ok(choices.into_iter().map(|(_, choice)| choice).collect());
        }
    };
    Ok(vec![Destination {
        location,
        label,
        waiting: false,
    }])
}

pub(super) fn open(services: AppServices, byte: bool, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let session = services.engine.read(cx).active_tab().id;
    let input = cx.new(|cx| InputState::new(window, cx));
    let form = cx.new(|cx: &mut Context<Form>| {
        let subscriptions = vec![
            cx.subscribe_in(&input, window, |this, _, event, w, cx| match event {
                InputEvent::PressEnter { .. } => this.submit(0, w, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            cx.observe(&services.engine, |_, _, cx| cx.notify()),
        ];
        Form {
            kind: if byte { Kind::Byte } else { Kind::Record },
            input,
            services,
            session,
            _subscriptions: subscriptions,
        }
    });
    let focus = Cell::new(true);
    window.open_dialog(cx, move |d, w, cx| {
        if focus.replace(false) {
            form.read(cx)
                .input
                .clone()
                .update(cx, |i, cx| i.focus(w, cx));
        }
        d.title("Go to")
            .centered()
            .w(px(560.))
            .on_ok(|_, _, _| false)
            .child(form.clone())
    });
}

struct Form {
    kind: Kind,
    session: SessionId,
    services: AppServices,
    input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Form {
    fn destinations(&self, cx: &App) -> Result<Vec<Destination>, &'static str> {
        let tab = self
            .services
            .engine
            .read(cx)
            .engine
            .try_active_tab()
            .ok_or("The source was closed.")?;
        if self.session != tab.id {
            return Err("Source changed. Reopen Go to for the new source.");
        }
        preview(tab, self.kind, &self.input.read(cx).value())
    }

    fn submit(&mut self, index: usize, w: &mut Window, cx: &mut Context<Self>) {
        if let Ok(choices) = self.destinations(cx)
            && let Some(choice) = choices.get(index)
        {
            w.close_dialog(cx);
            self.services
                .dispatch(AppCommand::Locate(choice.location), Some(w), cx);
        }
    }
}

impl Render for Form {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = self
            .services
            .engine
            .read(cx)
            .engine
            .try_active_tab()
            .filter(|tab| tab.id == self.session)
            .map(|tab| self.kind.hint(tab))
            .unwrap_or_default();
        let form = cx.entity().downgrade();
        let kind = segmented(
            "goto-kind",
            "Go to",
            self.kind,
            &[
                ("Record", Kind::Record),
                ("Time", Kind::Time),
                ("Byte", Kind::Byte),
                ("Field", Kind::Field),
            ],
            move |kind, w, cx| {
                let _ = form.update(cx, |this, cx| {
                    this.kind = kind;
                    this.input.update(cx, |input, cx| {
                        input.focus(w, cx);
                        input.select_all(w, cx);
                    });
                    cx.notify();
                });
            },
        );
        let choices = self.destinations(cx);
        let first = choices.as_ref().ok().and_then(|list| list.first());
        let label = if first.is_some_and(|item| item.waiting) {
            "Wait for time"
        } else {
            "Go to"
        };
        let results = match choices.as_ref() {
            Err(error) => div().child(
                readout("goto-warning", *error)
                    .text_color(colors::warning())
                    .child(*error),
            ),
            Ok(choices) if choices.len() > 1 => {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(choices.iter().enumerate().map(|(index, choice)| {
                        Button::new(("goto-result", index))
                            .ghost()
                            .small()
                            .w_full()
                            .accessibility_label(format!("Go to {}", choice.label))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .child(choice.label.clone()),
                            )
                            .on_click(cx.listener(move |this, _, w, cx| this.submit(index, w, cx)))
                    }))
            }
            _ => div().children(first.map(|choice| {
                readout("goto-preview", choice.label.clone())
                    .text_color(colors::accent())
                    .child(choice.label.clone())
            })),
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .child(div().flex().child(kind))
            .child(
                readout("goto-hint", hint.clone())
                    .text_color(colors::text_secondary())
                    .text_xs()
                    .child(hint),
            )
            .child(
                Input::new(&self.input)
                    .aria_label("Go to destination")
                    .cleanable(true),
            )
            .child(results.min_h(px(22.)).text_xs())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child("Enter to confirm · Esc to cancel"),
                    )
                    .child(
                        Button::new("goto-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("goto-confirm")
                            .primary()
                            .small()
                            .label(label)
                            .disabled(first.is_none())
                            .on_click(cx.listener(|this, _, w, cx| this.submit(0, w, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_parser_is_exact_and_rejects_partial_fields_or_overflow() {
        for (s, ms) in [
            ("132", 132),
            ("132 ms", 132),
            ("5.083s", 5083),
            ("1.20", 1200),
            ("01:24", 84000),
            ("-0.2s", -200),
            ("1:02:03.045", 3723045),
        ] {
            assert_eq!(parse_time(s), Some(ms), "{s}");
            assert_eq!(parse_time(&clock(ms).replace('−', "-")), Some(ms));
        }
        for s in [
            "",
            ":",
            "1:",
            ".2",
            "3.",
            "--1",
            "1.1234s",
            "1:60",
            "1:00:60",
            "0:0:0:1",
            "-+1",
            "999999999999999999:30",
            "1.2ms",
            "1:25ms",
        ] {
            assert_eq!(parse_time(s), None, "{s}");
        }
    }

    #[test]
    fn preview_resolves_the_visible_domain_and_checks_before_committing() {
        let session =
            analyzer_core::demo::http_flv_demo(analyzer_core::demo::build_demo_flv_bytes())
                .unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let before = tab.current_position();
        for (kind, valid, bad) in [
            (Kind::Time, "54ms", "12:24"),
            (Kind::Record, "#5", "#99999"),
            (Kind::Byte, "0x0", "0xFFFFFFFFFFFFFFFF"),
            (Kind::Field, "tag", "not_a_real_field"),
        ] {
            assert!(
                preview(&tab, kind, valid).is_ok_and(|v| !v.is_empty()),
                "{valid}"
            );
            assert!(preview(&tab, kind, bad).is_err(), "{bad}");
        }
        assert_eq!(tab.current_position(), before);
    }
}
