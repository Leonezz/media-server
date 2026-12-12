use analyzer_app::StageDataKind;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};

use crate::{
    presenters::{PresenterRegistry, StageRenderContext},
    stores::AppServices,
    theme::colors,
};

pub struct StagePanel {
    services: AppServices,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for StagePanel {}

impl Focusable for StagePanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for StagePanel {
    fn panel_name(&self) -> &'static str {
        "yams.stage"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for StagePanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 3 · STAGE & PROBE"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl StagePanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let video_source = |tab: &analyzer_app::SessionState| {
            let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
                return None;
            };
            tab.session.frame(frame_id).map(|f| (tab.id, f.track_id))
        };
        let mut source = video_source(services.engine.read(cx).active_tab());
        let sub_engine = cx.observe(&services.engine, move |this, store, cx| {
            // Keep a probe across frame steps, never across video tracks or tabs.
            if let Some(active) = video_source(store.read(cx).active_tab())
                && source.replace(active) != Some(active)
            {
                this.services
                    .viewport
                    .update(cx, |vp, _| vp.video = Default::default());
            }
            cx.notify();
        });
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub_engine, sub_vp],
        }
    }
}

impl Render for StagePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stage = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .stage_data
            .clone();
        let (presenter, contributors) = {
            let reg = cx.global::<PresenterRegistry>();
            (reg.stage_for(&stage), reg.stage_contributors())
        };

        let ctx = StageRenderContext {
            services: &self.services,
            stage: &stage,
        };
        let mut contributions = Vec::new();
        for contrib in contributors {
            contributions.extend(contrib.contribute(&ctx, window, cx));
        }

        let content = match presenter {
            Some(p) => p.render(&ctx, contributions, window, cx),
            None => {
                let hint = match &stage {
                    StageDataKind::Empty { hint } => *hint,
                    _ => "No stage presenter registered for item",
                };
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(colors::text_muted())
                    .child(hint)
                    .into_any_element()
            }
        };

        div()
            .size_full()
            .min_w(px(280.))
            .bg(colors::bg_canvas())
            .child(content)
    }
}
