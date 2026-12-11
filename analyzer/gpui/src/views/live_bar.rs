use gpui::{
    AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription,
    Window, div, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{state::WorkspaceState, theme::colors};

pub struct LiveBar {
    store: Entity<WorkspaceState>,
    url_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl LiveBar {
    pub fn new(store: Entity<WorkspaceState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(
                    "rtmp://127.0.0.1:1935/live/stream | http://...flv | rtsp://... | moq://...",
                )
                .default_value("rtmp://127.0.0.1:1935/live/stream")
        });

        let sub_store = cx.observe(&store, |_, _, cx| cx.notify());
        let sub_input = cx.subscribe_in(&url_input, window, Self::on_input_event);

        Self {
            store,
            url_input,
            _subscriptions: vec![sub_store, sub_input],
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.url_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    fn connect_current_url(&mut self, cx: &mut Context<Self>) {
        let url = self.url_input.read(cx).value().to_string();
        self.store.update(cx, |s, cx| {
            s.start_live_capture(&url, cx);
        });
    }

    fn on_input_event(
        &mut self,
        _state: &Entity<InputState>,
        event: &InputEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                self.store.update(cx, |s, cx| {
                    s.editing_input = true;
                    cx.notify();
                });
            }
            InputEvent::Blur => {
                self.store.update(cx, |s, cx| {
                    s.editing_input = false;
                    cx.notify();
                });
            }
            InputEvent::PressEnter { .. } => {
                self.connect_current_url(cx);
            }
            InputEvent::Change => {}
        }
    }
}

impl Render for LiveBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.store.read(cx).live_bar_open {
            return div().into_any_element();
        }

        div()
            .h(px(36.))
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap_2()
            .text_xs()
            .child(div().text_color(colors::config_cyan()).child("Stream URL:"))
            .child(div().flex_1().child(Input::new(&self.url_input).xsmall()))
            .child(
                Button::new("live-connect-btn")
                    .label("Connect & Pull (Enter)")
                    .xsmall()
                    .primary()
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.connect_current_url(cx);
                    })),
            )
            .child(
                Button::new("live-cancel-btn")
                    .label("Cancel")
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.store.update(cx, |s, cx| {
                            s.live_bar_open = false;
                            s.editing_input = false;
                            cx.notify();
                        });
                    })),
            )
            .into_any_element()
    }
}
