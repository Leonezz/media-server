//! One preview/commit path for the toolbar, shortcuts, and command palette.
//! The dialog never mutates a tab until a destination has been confirmed.
use std::borrow::Cow;
use std::cell::Cell;

use analyzer_app::{AppCommand, Location, SessionId, SessionState, TimeMatch};
use analyzer_core::EntityAnchor;
use gpui::{
    App, AppContext as _, Context, Entity, InteractiveElement as _, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, assets::IconName, div, px,
};
use gpui_kit::component::{
    Disableable as _, WindowExt as _,
    command::{CommandGroup, CommandItem},
    input::{Input, InputEvent, InputState, MoveDown, MoveUp},
};
use rust_i18n::t;

use crate::{
    components::{primary, readout, segmented, tool},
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
            Self::Record if tab.session.frames.is_empty() => t!("locate_empty").into(),
            Self::Record => t!(
                "locate_number_help",
                max_record = tab.session.frames.len() - 1
            )
            .into_owned(),
            Self::Time => t!("locate_time_help").into(),
            Self::Byte => {
                let bytes = tab.navigation_bytes();
                if bytes.source.is_empty() {
                    return t!("locate_no_bytes").into();
                }
                t!("locate_offset_help", domain = bytes.domain.label(), end = bytes.source.len() - 1 : {:X}).into_owned()
            }
            Self::Field => t!("locate_field_help").into(),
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

#[derive(PartialEq, Eq)]
struct Destination {
    label: String,
    location: Location,
    waiting: bool,
}

fn preview(
    tab: &SessionState,
    kind: Kind,
    raw: &str,
) -> Result<Vec<Destination>, Cow<'static, str>> {
    let input = raw.trim();
    if input.is_empty() {
        return Ok(vec![]);
    }
    let describe = |pin: analyzer_app::VideoPin| {
        let id = pin.frame;
        let f = tab.session.frame(id).ok_or(t!("locate_missing_record"))?;
        let producer = pin
            .selection
            .producer(&tab.session, id)
            .and_then(|action| tab.session.frame(action.record))
            .unwrap_or(f);
        let time = analyzer_app::VideoStep::at_selection(&tab.session, id, pin.selection)
            .at
            .map(|time| format!(" · PTS {}", analyzer_app::format_micros(time)))
            .unwrap_or_default();
        let visibility = if tab.frame_visible(id) {
            "".into()
        } else {
            t!("locate_hidden")
        };
        Ok::<_, Cow<'static, str>>(
            t!(
                "locate_record",
                clock = time,
                size = visibility,
                record = pin.label(),
                kind = analyzer_app::frame_badge(&tab.session, producer),
                track = f.track_id.0
            )
            .into_owned(),
        )
    };
    let (location, label) = match kind {
        Kind::Record if input.contains(':') => {
            let (location, pin) = tab.video_location(input).ok_or(t!("locate_out_of_range"))?;
            (location, describe(pin)?)
        }
        Kind::Record => {
            let number = input.strip_prefix('#').unwrap_or(input).trim_start();
            let index = decimal(number)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or(t!("locate_number_invalid"))?;
            let id = tab
                .session
                .frames
                .get(index)
                .ok_or(t!("locate_out_of_range"))?
                .id;
            (
                Location::Record(id),
                describe(analyzer_app::VideoPin {
                    frame: id,
                    selection: Default::default(),
                })?,
            )
        }
        Kind::Time => {
            let time = parse_time(input).ok_or(t!("locate_time_invalid"))?;
            let target = tab.time_target(time).ok_or(t!("locate_no_time"))?;
            let location = Location::Time(target);
            let desc = match tab.resolve_time(target) {
                TimeMatch::Nearest(id) => {
                    let hint = if tab
                        .session
                        .frame(id)
                        .is_some_and(|f| f.kind == analyzer_core::FrameKind::Audio)
                    {
                        t!("locate_audio")
                    } else {
                        t!("locate_video")
                    };
                    let selection = tab
                        .timed_display(target)
                        .map(|step| step.selection)
                        .unwrap_or_default();
                    format!(
                        "{hint} · {}",
                        describe(analyzer_app::VideoPin {
                            frame: id,
                            selection
                        })?
                    )
                }
                TimeMatch::Gap => t!("locate_gap", time = clock(target.pts_ms)).into_owned(),
                TimeMatch::NoClock => return Err(t!("locate_no_pts")),
                TimeMatch::Outside => return Err(t!("locate_outside")),
                TimeMatch::Indexing => {
                    return Ok(vec![Destination {
                        location,
                        label: t!("locate_notify", time = clock(time), track = target.track.0)
                            .into_owned(),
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
            .ok_or(t!("locate_offset_invalid"))?;
            let location = tab.byte_location(offset).ok_or(t!("locate_unindexed"))?;
            let bytes = tab.navigation_bytes();
            let value = bytes
                .source
                .slice(offset..offset + 1)
                .map_err(|_| t!("locate_missing_byte"))?[0];
            (
                location,
                t!("locate_byte_value", offset = offset : {:X}, bytes = offset, value = value : {:02X}, domain = bytes.domain.label()).into_owned(),
            )
        }
        Kind::Field => {
            let view = tab.inspect_view.as_ref().ok_or(t!("locate_no_tree"))?;
            let pattern = input.to_lowercase();
            let root = view.tree.root().map(|node| node.name()).unwrap_or("");
            let root_prefix = format!("{}.", root.to_lowercase());
            let pattern = pattern.strip_prefix(&root_prefix).unwrap_or(&pattern);
            if pattern.is_empty() {
                return Err(t!("locate_field_missing"));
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
                return Err(t!("locate_no_match"));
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

/// The palette and the full form share one resolution and ranking path.
/// Bare numbers are record IDs here. Explicit units and 0x disambiguate the
/// other coordinate systems without turning names like "sps" into times.
pub(super) struct QuickMatches {
    session: SessionId,
    anchor: EntityAnchor,
    query: String,
    kind: Kind,
    rows: Vec<Destination>,
}

impl QuickMatches {
    pub fn search(tab: &SessionState, query: &str) -> Option<Self> {
        let query = query.trim();
        let kind = if query.starts_with('#')
            || query.starts_with("display:")
            || query.starts_with("picture:")
            || decimal(query).is_some()
        {
            Kind::Record
        } else if query.starts_with("0x") || query.starts_with("0X") {
            Kind::Byte
        } else if parse_time(query).is_some() {
            Kind::Time
        } else if query.len() >= 2 && query.is_ascii() && !query.contains(char::is_whitespace) {
            Kind::Field
        } else {
            return None;
        };
        let rows = preview(tab, kind, query).ok()?;
        (!rows.is_empty()).then(|| Self {
            session: tab.id,
            anchor: tab.selection.anchor,
            query: query.to_owned(),
            kind,
            rows,
        })
    }

    pub fn group(&self) -> CommandGroup {
        let (title, icon) = match self.kind {
            Kind::Field => (t!("locate_tree"), IconName::Binary),
            Kind::Byte => (t!("locate_offset"), IconName::Binary),
            Kind::Time => (t!("locate_presentation"), IconName::Clock),
            Kind::Record => (t!("locate_media"), IconName::List),
        };
        let mut group = CommandGroup::new().label(title);
        for row in &self.rows {
            // A normalised label need not contain the input, e.g. 0x000a or 54ms.
            group = group.item(
                CommandItem::new()
                    .label(row.label.clone())
                    .icon(icon)
                    .keywords([self.query.clone()]),
            );
        }
        group
    }

    pub fn resolve(&self, tab: &SessionState, query: &str, row: usize) -> Option<Location> {
        if self.session != tab.id || self.query != query.trim() {
            return None;
        }
        let choice = self.rows.get(row)?;
        // A live source may have advanced while the palette was open. Local
        // addresses and node IDs can be reused by an entirely different frame.
        if matches!(
            choice.location,
            Location::Field { .. }
                | Location::Byte {
                    domain: analyzer_app::ByteDomain::Local,
                    ..
                }
        ) && self.anchor != tab.selection.anchor
        {
            return None;
        }
        let current = preview(tab, self.kind, query).ok()?;
        (current.get(row) == Some(choice)).then_some(choice.location)
    }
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
                InputEvent::PressEnter { .. } => this.submit(this.active, w, cx),
                InputEvent::Change => {
                    this.active = 0;
                    cx.notify();
                }
                _ => {}
            }),
            cx.observe(&services.engine, |_, _, cx| cx.notify()),
        ];
        Form {
            active: 0,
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
        d.title(t!("locate_go"))
            .centered()
            .w(px(560.) * crate::design::current().text_size.factor())
            .on_ok(|_, _, _| false)
            .child(form.clone())
    });
}

struct Form {
    active: usize,
    kind: Kind,
    session: SessionId,
    services: AppServices,
    input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl Form {
    fn destinations(&self, cx: &App) -> Result<Vec<Destination>, Cow<'static, str>> {
        let tab = self
            .services
            .engine
            .read(cx)
            .engine
            .try_active_tab()
            .ok_or(t!("locate_closed"))?;
        if self.session != tab.id {
            return Err(t!("locate_changed"));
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
            t!("locate_go"),
            self.kind,
            &[
                (t!("stage_record"), Kind::Record),
                (t!("locate_time"), Kind::Time),
                (t!("locate_bytes"), Kind::Byte),
                (t!("locate_field"), Kind::Field),
            ],
            move |kind, w, cx| {
                let _ = form.update(cx, |this, cx| {
                    this.kind = kind;
                    this.active = 0;
                    this.input.update(cx, |input, cx| {
                        input.focus(w, cx);
                        input.select_all(w, cx);
                    });
                    cx.notify();
                });
            },
        );
        let choices = self.destinations(cx);
        let count = choices.as_ref().map_or(0, Vec::len);
        self.active = self.active.min(count.saturating_sub(1));
        let active = self.active;
        let first = choices.as_ref().ok().and_then(|list| list.get(active));
        let label = if first.is_some_and(|item| item.waiting) {
            t!("locate_on_index")
        } else {
            t!("locate_go")
        };
        let results = match choices.as_ref() {
            Err(error) => div().child(
                readout("goto-warning", error.clone())
                    .text_color(colors::warning())
                    .child(error.clone()),
            ),
            Ok(choices) if choices.len() > 1 => {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .children(choices.iter().enumerate().map(|(index, choice)| {
                        crate::components::toggle(tool(("goto-result", index)), index == active)
                            .w_full()
                            .tooltip(choice.label.clone())
                            .accessibility_label(
                                t!("locate_target", target = choice.label).into_owned(),
                            )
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
        use gpui::prelude::FluentBuilder as _;
        div()
            .when(count > 1, |panel| {
                panel
                    .capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
                        this.active = (active + 1) % count;
                        cx.stop_propagation();
                        cx.notify();
                    }))
                    .capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
                        this.active = (active + count - 1) % count;
                        cx.stop_propagation();
                        cx.notify();
                    }))
            })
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
                    .aria_label(t!("locate_destination"))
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
                            .child(if count > 1 {
                                t!("locate_choose")
                            } else {
                                t!("locate_confirm")
                            }),
                    )
                    .child(
                        tool("goto-cancel")
                            .label(t!("export_cancel"))
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        primary("goto-confirm")
                            .label(label)
                            .disabled(first.is_none())
                            .on_click(
                                cx.listener(|this, _, w, cx| this.submit(this.active, w, cx)),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameId;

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
    fn palette_previews_share_the_forms_coordinates_and_reject_stale_results() {
        let session =
            analyzer_inputs::demo::http_flv_demo(analyzer_inputs::demo::build_demo_flv_bytes())
                .unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session.clone());
        let (other, _) = SessionState::new(SessionId(2), "other".into(), None, false, session);
        let before = tab.current_position();
        for (input, kind) in [
            ("#7", Kind::Record),
            ("7", Kind::Record),
            ("0X000A", Kind::Byte),
            ("54 ms", Kind::Time),
            ("0.054s", Kind::Time),
            ("00:00.054", Kind::Time),
            ("tag", Kind::Field),
        ] {
            let results = QuickMatches::search(&tab, input).expect(input);
            assert_eq!(results.kind, kind);
            assert_eq!(
                results.resolve(&tab, input, 0),
                Some(preview(&tab, kind, input).unwrap()[0].location)
            );
            assert_eq!(results.resolve(&other, input, 0), None);
            assert_eq!(results.resolve(&tab, "sps", 0), None);
            assert_eq!(results.resolve(&tab, input, 99), None);
        }
        for input in [
            "",
            "  ",
            "#9999",
            "0x",
            "打开",
            "01:02:03:04",
            "no_such_field",
        ] {
            assert!(QuickMatches::search(&tab, input).is_none(), "{input}");
        }
        assert_eq!(tab.current_position(), before);
    }

    #[test]
    fn palette_field_then_recall_restores_a_video_probe_in_one_step() {
        use analyzer_app::{AnalysisView, WorkspaceEngine};
        let session =
            analyzer_inputs::demo::http_flv_demo(analyzer_inputs::demo::build_demo_flv_bytes())
                .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("demo".into(), None, session)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(FrameId(3)),
        });
        engine.active_tab_mut().video_focus.probe = Some((18, 23));
        let original = engine.active_tab().current_position();
        engine.reduce(AppCommand::TogglePositionMark);
        let query = "nalu_length";
        let matches = QuickMatches::search(engine.active_tab(), query).unwrap();
        let location = matches.resolve(engine.active_tab(), query, 0).unwrap();
        assert!(matches!(location, Location::Field { .. }));
        engine.reduce(AppCommand::Locate(location));
        let field = engine.active_tab().current_position();
        assert_eq!(field.view, AnalysisView::Bitstream);
        assert!(field.field.is_some());
        engine.reduce(AppCommand::NextPositionMark);
        assert_eq!(engine.active_tab().current_position(), original);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), field);
        engine.reduce(AppCommand::Locate(Location::Record(FrameId(7))));
        assert!(matches.resolve(engine.active_tab(), query, 0).is_none());
    }

    #[test]
    fn picture_locator_previews_the_exact_occurrence_and_never_labels_ivf_group_time_as_pts() {
        let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("svt.ivf", ivf.as_slice().into(), None).unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "svt".into(), None, false, session);
        let first = preview(&tab, Kind::Record, "display:1").unwrap().remove(0);
        let second = preview(&tab, Kind::Record, "display:2").unwrap().remove(0);
        let picture = preview(&tab, Kind::Record, "picture:1").unwrap().remove(0);
        assert_ne!(first.label, second.label);
        assert!(first.location != second.location && second.location != picture.location);
        for (query, expected) in [
            ("display:1", &first),
            ("display:2", &second),
            ("picture:1", &picture),
        ] {
            let palette = QuickMatches::search(&tab, query).unwrap();
            assert_eq!(palette.resolve(&tab, query, 0), Some(expected.location));
        }
        for destination in [first, second, picture] {
            assert!(!destination.label.contains("PTS"));
        }
        assert!(preview(&tab, Kind::Record, "display:3").is_err());
        assert!(preview(&tab, Kind::Time, "0ms").is_err());
    }

    #[test]
    fn preview_resolves_the_visible_domain_and_checks_before_committing() {
        let session =
            analyzer_inputs::demo::http_flv_demo(analyzer_inputs::demo::build_demo_flv_bytes())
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
