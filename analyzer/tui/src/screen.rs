use analyzer_app::{AnalysisView, OverviewClock, SessionState, format_micros};
use analyzer_core::EntityAnchor;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Paragraph, Wrap},
};

use crate::{
    ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel, wrap_lines},
    workspace::{Focus, Workspace},
};

const HELP: &[&str] = &[
    "1  Overview    2  Timing    3  Bitstream    4  Video    5  Audio",
    "Tab / Shift-Tab    Move focus between panels",
    "f                  Focus one panel or restore the layout",
    "↑ ↓ PgUp PgDn      Preview rows or scroll the overview",
    "Home End           First / last row",
    "Enter              Commit preview or follow an issue to its record",
    "Esc                Cancel input, preview, full panel or indexing",
    "← →                Records / packets / transport / signaling / issues",
    "t                  Cycle clocks in Timing (rows stay in source order)",
    "i                  Browse issues",
    "[ ]    ( )    { }  Step record / keyframe / issue",
    "g                  Go to #11, 90ms, packet:2, transport:1, signal:0, issue:0",
    "g                  Hex byte or bit (0x2E7BEB.1), field name or path",
    "g                  picture:1 for a reconstruction, display:2 for an output",
    "Syntax             ←→ fold / open   Enter inspect   w watch",
    "                   , . layer   < > sibling   a attachment   u return",
    "Bytes              Arrows move   Space bit mode   b byte domain",
    "Video              g pixel:326,325   arrows move   c center   p plane",
    "                   s source syntax   r trace / close trace",
    "References         ←→ slice   ↑↓ reference   Enter select / follow",
    "Audio              g sample:912,0   ←→ sample / bin   ↑↓ channel",
    "                   w waveform / FFT   +/- zoom   PgUp PgDn pan",
    "Audio detail       ←→ source   Enter reveal   ↑↓ scroll",
    ":                  Filter records (empty clears the filter)",
    "h    n N           Filter / highlight, next / previous match",
    "m    M             Mark this position / go to next mark",
    "Backspace    F     Back / forward through visited anchors",
    "o    T    x        Open a file, next tab, close current tab",
    "C                  Compare A/B · Tab other source · t clock · x swap",
    "I    O    R        Start / end inclusive record range, clear range",
    "e    D             Export marked clip or save a diagnostic report",
    "y                  Review a CLI command or JSON plan · Enter print and exit",
    "P    L    S        Freeze updates, follow / pin, stop capture",
    "                   Capture budgets still apply while frozen",
    "/                  Find an action by name, ↑↓ choose and Enter run",
    "?                  Toggle help",
    "q    Ctrl-C        Quit / interrupt",
];

impl Workspace {
    pub fn draw(&mut self, frame: &mut Frame<'_>) {
        self.content(frame);
        if self.monochrome {
            for cell in &mut frame.buffer_mut().content {
                cell.fg = Color::Reset;
                cell.bg = Color::Reset;
            }
        }
    }

    fn content(&mut self, frame: &mut Frame<'_>) {
        let screen = frame.area();
        if self.export.active() {
            self.export.render(frame, screen);
            return;
        }
        if let Some(preview) = &mut self.preview {
            preview.render(frame, screen);
            return;
        }
        if screen.width < 32 || screen.height < 8 {
            frame.render_widget(
                Paragraph::new("Resize to 32×8 or larger · q quit").wrap(Wrap { trim: true }),
                screen,
            );
            return;
        }
        if let Some(compare) = &mut self.comparison {
            compare.set_partial_source(
                self.live
                    .as_ref()
                    .filter(|l| l.partial)
                    .map(|l| l.session_id()),
            );
            compare.render(frame, screen, &self.engine);
            return;
        }
        let [heading, context, body, status, keys] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Fill(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(screen);
        let Some(tab) = self.engine.try_active_tab() else {
            frame.render_widget(Line::styled(" YAMS PROBE", ACCENT), heading);
            if let Some(job) = &self.opening {
                frame.render_widget(Line::raw(job.progress()), context);
            }
            if let Some(live) = &self.live {
                frame.render_widget(Line::raw(live.status()), context);
                frame.render_widget(Line::styled(" S stop    q quit", DIM), keys);
                return;
            }
            frame.render_widget(Line::styled(" Esc cancel    q quit", DIM), keys);
            return;
        };
        let view = tab.analysis_view;
        let tabs = if self.engine.tabs.len() > 1 {
            let n = self
                .engine
                .tabs
                .iter()
                .position(|t| t.id == tab.id)
                .expect("active tab");
            format!("  {}/{} ", n + 1, self.engine.tabs.len())
        } else {
            "  ".into()
        };
        let mut header = vec![];
        if heading.width >= 80 {
            header.push(Span::styled(" YAMS PROBE  ", ACCENT));
        }
        for (i, item) in AnalysisView::ALL.into_iter().enumerate() {
            if heading.width < 64 && item != view {
                continue;
            }
            let style = if item == view {
                SELECTED
            } else if !tab.view_available(item) {
                DIM
            } else {
                Style::default()
            };
            header.push(Span::styled(
                format!(" {} {} ", i + 1, item.label_in("en")),
                style,
            ));
        }
        let capture = self.live.as_ref().filter(|l| l.session_id() == tab.id);
        if let Some(live) = capture {
            let phase = if live.partial {
                "SNAPSHOT partial"
            } else if live.done() {
                "SNAPSHOT"
            } else if !tab.live.is_live {
                "STOPPING"
            } else if tab.live.paused {
                "FROZEN"
            } else if tab.live.following {
                "FOLLOW"
            } else {
                "PINNED"
            };
            header.push(Span::styled(format!(" {phase} "), ACCENT));
        }
        if let Some(index) = analyzer_inputs::ingest::elementary::assemblies(&tab.session) {
            if let Some(point) = index.requested_vvc_operating_point() {
                header.push(Span::styled(
                    format!(" OLS {} / HTID {} ", point.ols_index(), point.highest_tid()),
                    ACCENT,
                ));
            } else if let Some(point) = index.requested_av2_operating_point() {
                header.push(Span::styled(format!(" AV2 {point} "), ACCENT));
            }
            if index.av2_complete_stream() {
                header.push(Span::styled(" AV2 COMPLETE STREAM ", ACCENT));
            }
        }
        header.push(Span::styled(format!("{tabs}{}", clean(&tab.title)), DIM));
        frame.render_widget(Line::from(header), heading);
        frame.render_widget(Line::raw(context_line(tab)), context);

        if let Some(top) = &mut self.help {
            render_help(frame, body, top);
            frame.render_widget(Line::styled(" ↑↓ scroll    ? or Esc close", ACCENT), keys);
            return;
        }
        self.browser.sync(tab);
        let [list, main, detail] = panes(body, self.focus, self.full);
        if !list.is_empty() {
            self.browser
                .render_list(frame, list, tab, self.focus == Focus::List);
        }
        if !main.is_empty() {
            let focused = self.focus == Focus::Main;
            match view {
                AnalysisView::Overview => {
                    overview(frame, main, tab, focused, &mut self.overview_scroll)
                }
                AnalysisView::Timing => self.browser.render_timing(frame, main, tab, focused),
                AnalysisView::Bitstream => self.syntax.render_tree(frame, main, tab, focused),
                AnalysisView::Video => {
                    self.video
                        .render_main(frame, main, tab, self.media.picture(tab), focused)
                }
                AnalysisView::Audio => {
                    self.audio
                        .render_main(frame, main, tab, self.media.audio(tab), focused)
                }
            }
        }
        if !detail.is_empty() {
            let focused = self.focus == Focus::Detail;
            match view {
                AnalysisView::Bitstream => self.syntax.render_bytes(frame, detail, tab, focused),
                AnalysisView::Video => {
                    self.video
                        .render_detail(frame, detail, tab, self.media.picture(tab), focused)
                }
                AnalysisView::Audio => {
                    self.audio
                        .render_detail(frame, detail, tab, self.media.audio(tab), focused)
                }
                _ => self.browser.render_detail(frame, detail, tab, focused),
            }
        }

        let (line, style) = if let Some(notice) = &self.notice {
            (clean(notice), WARNING)
        } else if self.editor.as_ref().is_some_and(|e| e.stale(tab.id)) {
            (
                "Source changed · Enter or Esc cancels this input".into(),
                WARNING,
            )
        } else if let Some(editor) = &self.editor {
            (editor.hint(), DIM)
        } else if self.browser.has_preview() {
            (
                "Preview  ·  Enter select    Esc cancel    Selection unchanged".into(),
                ACCENT,
            )
        } else if let Some(live) = capture.filter(|l| l.partial) {
            (live.status().to_owned(), WARNING)
        } else if view.track_kind().is_some() && !self.deep {
            (
                "Decoding disabled · build with --features tui,deep-analysis".into(),
                WARNING,
            )
        } else if self.units.busy() {
            (self.units.status(tab), ACCENT)
        } else if self.video.busy() {
            (
                "Reconstructing selected sample…  ·  r cancel".into(),
                ACCENT,
            )
        } else if self.media.busy() {
            ("Decoding selection…  ·  navigate to cancel".into(), ACCENT)
        } else if let Some(job) = &self.opening {
            (format!("{}  ·  Esc cancel", job.progress()), ACCENT)
        } else if let Some(error) = &tab.filter.filter_error {
            (
                format!("{}  ·  : edit filter", error.public_message()),
                WARNING,
            )
        } else if let Some((notice, is_error)) = &self.engine.status_message {
            (
                clean(notice.text("en")),
                if *is_error { WARNING } else { ACCENT },
            )
        } else if let Some(live) = capture {
            let style = if live.partial { WARNING } else { DIM };
            (live.status().to_owned(), style)
        } else if tab.filter.has_active_query() {
            (
                format!(
                    "{:?}  {} matches  ·  {}  ·  n/N step",
                    tab.filter.filter_mode,
                    tab.filter.filter_matches.len(),
                    clean(&tab.filter.filter_input)
                ),
                ACCENT,
            )
        } else {
            let summary = &tab.session.summary;
            let marks = if tab.position_count() > 0 {
                format!("    {} marks", tab.position_count())
            } else {
                String::new()
            };
            (
                format!(
                    "{}    {} records    {} errors    {} warnings{marks}",
                    self.browser.label(),
                    summary.frame_count,
                    summary.error_count,
                    summary.warning_count
                ),
                DIM,
            )
        };
        frame.render_widget(Line::styled(format!(" {line}"), style), status);
        if let Some(editor) = &self.editor {
            editor.render(frame, keys);
        } else {
            let hints = match keys.width {
                _ if tab.live.is_live && self.focus == Focus::List => {
                    " P freeze   L follow/pin   S stop   ? help   q quit"
                }
                0..=58 => " ? help  Tab focus  g go  q quit",
                _ if view == AnalysisView::Bitstream && self.focus == Focus::Main => {
                    " ? help   Tab bytes   ←→ fold   , . layer   w watch   q quit"
                }
                _ if view == AnalysisView::Bitstream && self.focus == Focus::Detail => {
                    " ? help   Shift-Tab tree   Space bits   b domain   q quit"
                }
                _ if view == AnalysisView::Video
                    && self.focus == Focus::Main
                    && self
                        .media
                        .picture(tab)
                        .is_some_and(|p| p.state.frame().is_some())
                    && !crate::video::Video::can_replay(self.media.picture(tab)) =>
                {
                    " ? help   g pixel:x,y   p plane   s syntax   [ ] step   q quit"
                }
                _ if view == AnalysisView::Video
                    && self.focus != Focus::List
                    && !crate::video::Video::can_replay(self.media.picture(tab)) =>
                {
                    " ? help   Tab focus   s syntax   [ ] step   q quit"
                }
                _ if view == AnalysisView::Video && self.focus == Focus::Main => {
                    " ? help   g pixel:x,y   p plane   s syntax   r trace   q quit"
                }
                _ if view == AnalysisView::Video && self.focus == Focus::Detail => {
                    " ? help   ↑↓ select   Enter follow   r trace   s syntax   q quit"
                }
                _ if view == AnalysisView::Audio && self.focus == Focus::Main => {
                    " ? help   g sample:n,ch   ↑↓ channel   w FFT/PCM   +/- zoom   q quit"
                }
                _ if view == AnalysisView::Audio && self.focus == Focus::Detail => {
                    " ? help   ↑↓ scroll   ←→ source   Enter reveal   q quit"
                }
                59..=99 => " ? help   Tab focus   g go   i issues   / actions   q quit",
                120.. => {
                    " ? help   Tab focus   ↑↓ preview   Enter select   g go   : filter   i issues   y CLI   C compare   / actions   q quit"
                }
                _ => {
                    " ? help   Tab focus   ↑↓ preview   Enter select   g go   : filter   i issues   / actions   q quit"
                }
            };
            frame.render_widget(Line::styled(hints, ACCENT), keys);
        }
    }
}

fn panes(area: Rect, focus: Focus, full: bool) -> [Rect; 3] {
    let none = Rect::default();
    if full || area.width < 80 {
        return match focus {
            Focus::List => [area, none, none],
            Focus::Main => [none, area, none],
            Focus::Detail => [none, none, area],
        };
    }
    let side = (area.width / 4).clamp(26, 42);
    if area.width >= 120 {
        Layout::horizontal([
            Constraint::Length(side),
            Constraint::Fill(1),
            Constraint::Length(side + 4),
        ])
        .areas(area)
    } else if focus == Focus::List {
        let [left, right] =
            Layout::horizontal([Constraint::Length(side), Constraint::Fill(1)]).areas(area);
        [left, right, none]
    } else {
        let [left, right] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(side + 4)]).areas(area);
        [none, left, right]
    }
}

fn context_line(tab: &SessionState) -> String {
    let session = &tab.session;
    let mut text = match tab.selection.anchor {
        EntityAnchor::Issue(id) => format!("Issue #{}  ", id.0),
        EntityAnchor::Packet(id) => format!("Packet #{}  ", id.0),
        EntityAnchor::Transport(id) => format!("Transport #{}  ", id.0),
        EntityAnchor::Signaling(id) => format!("Signaling #{}  ", id.0),
        EntityAnchor::TrackConfig(track) => format!("T{} config  ", track.0),
        EntityAnchor::TrackTime { track, pts_us } => {
            format!("T{} gap  {}  ", track.0, format_micros(pts_us))
        }
        EntityAnchor::ContainerHeader => "Container header  ".to_owned(),
        EntityAnchor::SourceBytes(start) => format!("Source 0x{start:X}  "),
        EntityAnchor::SubUnit(id) => format!("Unit #{}  ", id.0),
        EntityAnchor::Frame(_) => String::new(),
    };
    if let Some(record) = tab.inspected_frame().and_then(|id| session.frame(id)) {
        text.push_str(&format!(
            "#{}   T{} {}   ",
            record.id.0,
            record.track_id.0,
            clean(record.codec.short_name())
        ));
        if let Some(pts) = session.presentation_time_us(record.id) {
            text.push_str(&format!("PTS {}   ", format_micros(pts)));
        }
        if let Some(dts) = session.decode_time_us(record.id) {
            text.push_str(&format!("DTS {}   ", format_micros(dts)));
        }
        text.push_str(&format!("{} B", session.frame_byte_len(record.id)));
    }
    let mark = if tab.position_marked() { "*" } else { " " };
    if let Some((start, end)) = tab.frame_range() {
        format!("{mark}I/O #{start}..#{end}   {text}")
    } else {
        format!("{mark}{text}")
    }
}

fn overview(frame: &mut Frame<'_>, area: Rect, tab: &SessionState, focused: bool, top: &mut usize) {
    let data = tab.overview();
    let summary = data.summary;
    let inner = panel(
        frame,
        area,
        &format!("{} · {:?}", summary.format.short_label(), data.source),
        focused,
    );
    if inner.is_empty() {
        return;
    }
    let mut rows = vec![
        Line::styled("Source", ACCENT),
        Line::raw(format!(
            "{} bytes   {} packets",
            summary.total_bytes, summary.packet_count
        )),
        Line::raw(format!(
            "{} records   {} keyframes",
            summary.frame_count, summary.keyframe_count
        )),
        Line::raw(match data.clock {
            OverviewClock::DecodeMillis(ms) => format!("Decode span     {ms} ms"),
            OverviewClock::PresentationMicros(us) => {
                format!("Presentation    {}", format_micros(us))
            }
            OverviewClock::MediaDuration {
                millis,
                presentations,
            } => format!("Media  {millis} ms   {presentations} presentations"),
            OverviewClock::TrackLocal => "Track-local clocks".into(),
            OverviewClock::Unavailable => "No source clock".into(),
        }),
        Line::raw(""),
        Line::styled(format!("Tracks   {}", data.tracks.len()), ACCENT),
    ];
    for track in &data.tracks {
        let t = track.track;
        let spec = if let (Some(w), Some(h)) = (t.width, t.height) {
            format!("  {w}×{h}")
        } else if let Some(hz) = t.sample_rate {
            format!("  {hz} Hz")
        } else {
            String::new()
        };
        rows.push(Line::raw(format!(
            "T{}  {:?}  {}{spec}   {} record{}",
            t.id.0,
            t.kind,
            clean(t.codec.short_name()),
            track.records,
            if track.records == 1 { "" } else { "s" }
        )));
        if let Some(status) = &track.status {
            rows.push(Line::styled(format!("    {}", clean(status)), DIM));
        }
        if let Some(reason) = &track.status_reason {
            rows.push(Line::styled(format!("    {}", clean(reason)), WARNING));
        }
    }
    rows.push(Line::raw(""));
    rows.push(Line::styled(
        format!("Issues   {}    [i] browse", data.total_issue_count),
        ACCENT,
    ));
    for item in &data.issue_groups {
        let group = &item.group;
        rows.push(Line::styled(
            format!(
                "{}  {}  ×{}",
                group.severity.label(),
                clean(&group.code),
                group.count
            ),
            if group.severity == analyzer_core::DiagnosticSeverity::Info {
                DIM
            } else {
                WARNING
            },
        ));
    }
    let mut rows = wrap_lines(rows, inner.width.into());
    *top = (*top).min(rows.len().saturating_sub(inner.height as usize));
    frame.render_widget(Paragraph::new(rows.split_off(*top)), inner);
}

fn render_help(frame: &mut Frame<'_>, body: Rect, top: &mut usize) {
    let inner = panel(frame, body, "Keyboard", true);
    let mut rows = wrap_lines(
        HELP.iter().copied().map(Line::raw).collect(),
        inner.width.into(),
    );
    *top = (*top).min(rows.len().saturating_sub(inner.height as usize));
    frame.render_widget(Paragraph::new(rows.split_off(*top)), inner);
}
