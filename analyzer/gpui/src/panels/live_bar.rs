use analyzer_app::AppCommand;
use gpui::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement, Render,
    Styled, Subscription, Window, div, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};

use crate::{stores::AppServices, theme::colors};

pub struct LiveBar {
    services: AppServices,
    url_input: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl LiveBar {
    pub fn new(services: AppServices, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let url_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(
                    "rtmp://127.0.0.1:1935/live/stream | http://...flv | rtsp://... | moq://...",
                )
                .default_value("rtmp://127.0.0.1:1935/live/stream")
        });

        let sub_store = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_input = cx.subscribe_in(&url_input, window, Self::on_input_event);

        Self {
            services,
            url_input,
            _subscriptions: vec![sub_store, sub_input],
        }
    }

    pub fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.url_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.url_input.read(cx).focus_handle(cx).is_focused(window)
    }

    fn connect_current_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.url_input.read(cx).value().to_string();
        self.services
            .dispatch(AppCommand::StartLiveCapture(url), Some(window), cx);
    }

    fn on_input_event(
        &mut self,
        _state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Focus => {
                self.services
                    .dispatch(AppCommand::SetEditingInput(true), Some(window), cx);
            }
            InputEvent::Blur => {
                self.services
                    .dispatch(AppCommand::SetEditingInput(false), Some(window), cx);
            }
            InputEvent::PressEnter { .. } => {
                self.connect_current_url(window, cx);
            }
            InputEvent::Change => {}
        }
    }
}

impl Render for LiveBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.services.engine.read(cx).engine.live_bar_open {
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
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.connect_current_url(window, cx);
                    })),
            )
            .child(
                Button::new("live-cancel-btn")
                    .label("Cancel")
                    .tooltip("Close stream input (Esc)")
                    .xsmall()
                    .ghost()
                    .on_click(cx.listener(|this, _ev, window, cx| {
                        this.services
                            .dispatch(AppCommand::ToggleLiveBar, Some(window), cx);
                    })),
            )
            .into_any_element()
    }
}
