use analyzer_core::{FrameId, FrameKind};
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder, px, uniform_list,
};

use crate::{
    state::{ListViewTab, SessionTab},
    theme::colors,
    views::workbench::AnalyzerWorkbench,
};

pub fn render_list_zone(
    tab: &SessionTab,
    _window: &mut Window,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let active_tab = tab.list_tab;
    let visible_len = match active_tab {
        ListViewTab::MediaFrames => tab.visible_frame_ids.len(),
        ListViewTab::Packets => tab.session.packets.len(),
        ListViewTab::Signaling => tab.session.signaling.len(),
    };

    div()
        .w(px(360.))
        .min_w(px(280.))
        .h_full()
        .bg(colors::bg_panel())
        .border_r_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        // Header tabs
        .child(
            div()
                .h(px(34.))
                .px_2()
                .border_b_1()
                .border_color(colors::border())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(view_tab_btn(
                            "Frames",
                            tab.session.frames.len(),
                            active_tab == ListViewTab::MediaFrames,
                            ListViewTab::MediaFrames,
                            cx,
                        ))
                        .child(view_tab_btn(
                            "Packets",
                            tab.session.packets.len(),
                            active_tab == ListViewTab::Packets,
                            ListViewTab::Packets,
                            cx,
                        ))
                        .child(view_tab_btn(
                            "Signaling",
                            tab.session.signaling.len(),
                            active_tab == ListViewTab::Signaling,
                            ListViewTab::Signaling,
                            cx,
                        )),
                ),
        )
        // Virtualized list body
        .child(
            div().flex_1().min_h_0().w_full().p_1().child(
                uniform_list(
                    "zone2-list",
                    visible_len,
                    cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                        let tab = this.active_tab();
                        match tab.list_tab {
                            ListViewTab::MediaFrames => range
                                .map(|row_idx| {
                                    render_frame_row(tab, row_idx, cx).into_any_element()
                                })
                                .collect(),
                            ListViewTab::Packets => range
                                .map(|row_idx| {
                                    render_packet_row(tab, row_idx, cx).into_any_element()
                                })
                                .collect(),
                            ListViewTab::Signaling => range
                                .map(|row_idx| {
                                    render_signaling_row(tab, row_idx, cx).into_any_element()
                                })
                                .collect(),
                        }
                    }),
                )
                .h_full(),
            ),
        )
}

fn view_tab_btn(
    label: &'static str,
    count: usize,
    active: bool,
    target: ListViewTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .id(("list-tab", target as u8 as usize))
        .px_2()
        .py(px(3.))
        .rounded_sm()
        .text_xs()
        .cursor_pointer()
        .bg(if active {
            colors::bg_elevated()
        } else {
            colors::bg_panel()
        })
        .text_color(if active {
            colors::text_primary()
        } else {
            colors::text_muted()
        })
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.active_tab_mut().list_tab = target;
            cx.notify();
        }))
        .child(format!("{label} ({count})"))
}

fn render_frame_row(
    tab: &SessionTab,
    row_idx: usize,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let Some(&(frame_id, matched)) = tab.visible_frame_ids.get(row_idx) else {
        return div().into_any_element();
    };
    let Some(frame) = tab.session.frame(frame_id) else {
        return div().into_any_element();
    };

    let is_selected = tab.selected_frame == Some(frame_id);
    let is_expanded = tab.expanded_frame == Some(frame_id);
    let issues = tab.session.issues_for_frame(frame_id);
    let has_issue = frame.is_corrupted || !issues.is_empty();
    let sub_units = tab.session.sub_units_of(frame_id);

    let badge_color = if has_issue {
        colors::error_crimson()
    } else if frame.is_error_propagated {
        colors::warn_amber()
    } else {
        match frame.kind {
            FrameKind::VideoKey => colors::keyframe_indigo(),
            FrameKind::VideoDelta => colors::delta_slate(),
            FrameKind::Audio => colors::audio_emerald(),
            FrameKind::Config => colors::config_cyan(),
            FrameKind::Script | FrameKind::Signaling => colors::text_muted(),
        }
    };

    let row_bg = if is_selected {
        colors::accent_blue_dim()
    } else if has_issue {
        colors::error_crimson_dim()
    } else if frame.is_error_propagated {
        colors::warn_amber_dim()
    } else {
        colors::bg_panel()
    };

    div()
        .id(("frame-row", row_idx))
        .w_full()
        .mb(px(2.))
        .px_2()
        .py(px(5.))
        .rounded_sm()
        .bg(row_bg)
        .border_1()
        .border_color(if is_selected {
            colors::accent_blue()
        } else {
            colors::border()
        })
        .opacity(if matched { 1.0 } else { 0.32 })
        .flex()
        .flex_col()
        .gap_1()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, window, cx| {
            this.active_tab_mut().select_frame(frame_id, window);
            cx.notify();
        }))
        // Main single-line metadata row
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_color(colors::text_muted())
                                .child(format!("#{:03}", frame.index)),
                        )
                        .child(
                            div()
                                .px_1()
                                .py(px(1.))
                                .rounded_sm()
                                .bg(badge_color)
                                .text_color(colors::text_primary())
                                .child(frame.kind.short_badge()),
                        )
                        .child(
                            div()
                                .text_color(colors::text_primary())
                                .child(frame.codec.short_name().to_owned()),
                        )
                        .when(!sub_units.is_empty(), |el| {
                            el.child(
                                div()
                                    .id(("expand-su", row_idx))
                                    .px_1()
                                    .rounded_sm()
                                    .bg(colors::bg_elevated())
                                    .text_color(colors::text_secondary())
                                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                                        let tab = this.active_tab_mut();
                                        tab.expanded_frame = if tab.expanded_frame == Some(frame_id)
                                        {
                                            None
                                        } else {
                                            Some(frame_id)
                                        };
                                        cx.notify();
                                    }))
                                    .child(if is_expanded {
                                        format!("▼ {} sub", sub_units.len())
                                    } else {
                                        format!("▶ {} sub", sub_units.len())
                                    }),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_color(colors::text_secondary())
                        .child(format!("P:{}ms", frame.pts_ms))
                        .child(format!("{}B", frame.byte_range.len())),
                ),
        )
        // Expanded Sub-Unit pills (click switches Zone 4 Lineage & SyntaxTree immediately)
        .when(is_expanded && !sub_units.is_empty(), |el| {
            el.child(div().flex().flex_wrap().gap_1().pt_1().children(
                sub_units.into_iter().enumerate().map(|(su_i, su)| {
                    let su_id = su.id;
                    div()
                        .id(("su-pill", su_i))
                        .px_2()
                        .py(px(2.))
                        .rounded_sm()
                        .bg(colors::bg_elevated())
                        .border_1()
                        .border_color(colors::border_bright())
                        .text_xs()
                        .text_color(colors::accent_blue())
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            this.active_tab_mut().select_sub_unit(su_id, window);
                            cx.notify();
                        }))
                        .child(su.label.clone())
                }),
            ))
        })
        .into_any_element()
}

fn render_packet_row(
    tab: &SessionTab,
    row_idx: usize,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let Some(pkt) = tab.session.packets.get(row_idx) else {
        return div().into_any_element();
    };
    let linked_frame: Option<FrameId> = pkt.frame_id;
    let is_selected = linked_frame.is_some() && linked_frame == tab.selected_frame;

    div()
        .id(("pkt-row", row_idx))
        .w_full()
        .mb(px(2.))
        .px_2()
        .py(px(4.))
        .rounded_sm()
        .bg(if is_selected {
            colors::accent_blue_dim()
        } else {
            colors::bg_surface()
        })
        .border_1()
        .border_color(if is_selected {
            colors::accent_blue()
        } else {
            colors::border()
        })
        .text_xs()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, window, cx| {
            if let Some(fid) = linked_frame {
                this.active_tab_mut().select_frame(fid, window);
                cx.notify();
            }
        }))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(colors::text_muted())
                        .child(format!("PKT #{}", pkt.index)),
                )
                .child(
                    div()
                        .text_color(colors::text_primary())
                        .child(pkt.summary.clone()),
                ),
        )
        .child(
            div()
                .text_color(colors::text_secondary())
                .child(format!("{} B", pkt.byte_range.len())),
        )
        .into_any_element()
}

fn render_signaling_row(
    tab: &SessionTab,
    row_idx: usize,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let Some(sig) = tab.session.signaling.get(row_idx) else {
        return div().into_any_element();
    };
    let linked_frame = sig.frame_id;
    div()
        .id(("sig-row", row_idx))
        .w_full()
        .mb(px(2.))
        .px_2()
        .py(px(5.))
        .rounded_sm()
        .bg(colors::bg_surface())
        .border_1()
        .border_color(colors::border())
        .text_xs()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, window, cx| {
            if let Some(fid) = linked_frame {
                this.active_tab_mut().select_frame(fid, window);
                cx.notify();
            }
        }))
        .flex()
        .items_center()
        .justify_between()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .text_color(colors::config_cyan())
                        .child(sig.protocol.clone()),
                )
                .child(
                    div()
                        .text_color(colors::text_primary())
                        .child(sig.summary.clone()),
                ),
        )
        .child(
            div()
                .text_color(colors::text_muted())
                .child(format!("{} ms", sig.timestamp_us / 1000)),
        )
        .into_any_element()
}
