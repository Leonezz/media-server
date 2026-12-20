//! Numeric probe entry is scoped to the picture the user saw when opening it.
use std::borrow::Cow;
use std::cell::Cell;

use crate::{
    design::colors,
    stores::{AppServices, EngineStore},
};
use analyzer_app::{SessionId, StageDataKind};
use analyzer_core::FrameId;
use analyzer_decode::DecodeState;
use gpui::{
    App, AppContext as _, Context, Entity, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_kit::component::{
    Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState},
};
use rust_i18n::t;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    session: SessionId,
    id: FrameId,
    width: u32,
    height: u32,
}
fn target(store: &EngineStore) -> Option<Target> {
    // A closing dialog can still render after the last source is removed.
    let tab = store.engine.try_active_tab()?;
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return None;
    };
    let f = store.active_decode_state().and_then(DecodeState::frame)?;
    (store.engine.secondary_tab().is_none()
        && store.active_prediction().is_none()
        && f.width > 0
        && f.height > 0)
        .then_some(Target {
            session: tab.id,
            id: frame_id,
            width: f.width,
            height: f.height,
        })
}

fn coordinates(s: &str, w: u32, h: u32) -> Result<(u32, u32), Cow<'static, str>> {
    let parse = |field: &str| {
        field
            .trim()
            .parse::<u32>()
            .map_err(|_| t!("coordinates_invalid"))
    };
    let (x, y) = s.split_once(',').ok_or(t!("coordinates_comma"))?;
    let (x, y) = (parse(x)?, parse(y)?);
    if x >= w || y >= h {
        return Err(t!("coordinates_outside"));
    }
    Ok((x, y))
}

pub(super) fn open(services: AppServices, w: &mut Window, cx: &mut App) {
    if w.has_active_dialog(cx) {
        return;
    }
    let Some(destination) = target(services.engine.read(cx)) else {
        return;
    };
    let initial = services
        .viewport
        .read(cx)
        .video
        .probe()
        .unwrap_or((destination.width / 2, destination.height / 2));
    let input =
        cx.new(|cx| InputState::new(w, cx).default_value(format!("{}, {}", initial.0, initial.1)));
    let form = cx.new(|cx: &mut Context<PixelForm>| {
        let subs = vec![
            cx.subscribe_in(&input, w, |this, _, event, w, cx| match event {
                InputEvent::PressEnter { .. } => this.submit(w, cx),
                InputEvent::Change => cx.notify(),
                _ => {}
            }),
            cx.observe(&services.engine, |_, _, cx| cx.notify()),
        ];
        PixelForm {
            services,
            input,
            destination,
            _subscriptions: subs,
        }
    });
    let first = Cell::new(true);
    w.open_dialog(cx, move |d, w, cx| {
        if first.replace(false) {
            form.read(cx)
                .input
                .clone()
                .update(cx, |input, cx| input.focus(w, cx));
        }
        d.title(t!("coordinates_title", frame = destination.id.0).into_owned())
            .centered()
            .w(px(370.))
            .on_ok(|_, _, _| false)
            .child(form.clone())
    });
}

struct PixelForm {
    services: AppServices,
    input: Entity<InputState>,
    destination: Target,
    _subscriptions: Vec<Subscription>,
}
impl PixelForm {
    fn position(&self, cx: &App) -> Result<(u32, u32), Cow<'static, str>> {
        if target(self.services.engine.read(cx)) != Some(self.destination) {
            return Err(t!("coordinates_changed"));
        }
        coordinates(
            &self.input.read(cx).value(),
            self.destination.width,
            self.destination.height,
        )
    }
    fn submit(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if let Ok(point) = self.position(cx) {
            w.close_dialog(cx);
            super::update_video(&self.services.viewport, cx, |video| {
                video.locked = Some(point);
                if video.zoom.is_some() {
                    video.zoom_by(1., None);
                }
            });
            super::paired::follow_lock(&self.services, cx);
        }
    }
}

impl Render for PixelForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let position = self.position(cx);
        let hint = match &position {
            Ok((x, y)) => t!("coordinates_range", x = x, y = y).into_owned(),
            Err(error) => error.to_string(),
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(format!(
                "X 0–{}  ·  Y 0–{}",
                self.destination.width - 1,
                self.destination.height - 1
            ))
            .child(Input::new(&self.input).aria_label(t!("coordinates_label")))
            .child(
                div()
                    .text_xs()
                    .text_color(if position.is_ok() {
                        colors::text_secondary()
                    } else {
                        colors::warning()
                    })
                    .child(hint),
            )
            .child(
                Button::new("lock-entered-pixel")
                    .small()
                    .primary()
                    .label(t!("coordinates_pin"))
                    .disabled(position.is_err())
                    .on_click(cx.listener(|this, _, w, cx| this.submit(w, cx))),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closing_form_has_no_target_after_the_last_source_closes() {
        assert!(target(&EngineStore::new(vec![])).is_none());
    }

    #[test]
    fn validates_visible_pixels_without_silent_clamping() {
        assert_eq!(coordinates("0, 0", 64, 32), Ok((0, 0)));
        assert_eq!(coordinates("63,31", 64, 32), Ok((63, 31)));
        for bad in [
            "64,0",
            "0,32",
            "-1,0",
            "1,1,2",
            "12",
            "9.5,0",
            "0,4294967296",
        ] {
            assert!(coordinates(bad, 64, 32).is_err(), "{bad}");
        }
    }
}
