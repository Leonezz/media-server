//! Mounted only when Guide is on. Pointer motion and animation leave the
//! explanatory text alone. Only a selection or overlay change matters.
use analyzer_app::{AnalysisView, ContextGuide, SyncMode};
use analyzer_decode::DecodeState;
use gpui::{Context, IntoElement, Render, Subscription, Window, div};

use crate::{
    components::guide_note,
    stores::{AppServices, EngineStore, engine_store::TracePage, viewport::BlockOverlay},
};

pub(crate) struct GuideStrip {
    services: AppServices,
    overlay: BlockOverlay,
    _subscriptions: [Subscription; 2],
}

impl GuideStrip {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let overlay = services.viewport.read(cx).video.blocks;
        let engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let viewport = cx.observe(&services.viewport, |this, state, cx| {
            let overlay = state.read(cx).video.blocks;
            if overlay != this.overlay {
                this.overlay = overlay;
                cx.notify();
            }
        });
        Self {
            services,
            overlay,
            _subscriptions: [engine, viewport],
        }
    }

    fn guide(&self, store: &EngineStore) -> Option<ContextGuide> {
        let tab = store.engine.try_active_tab()?;
        if matches!(tab.analysis_view, AnalysisView::Audio | AnalysisView::Video)
            && !tab.media_gap()
        {
            if store.engine.secondary_tab().is_some() {
                let link = store.engine.sync_link;
                let mode = if link.locked {
                    link.mode
                } else {
                    SyncMode::Off
                };
                return Some(comparison(mode));
            }
            if tab.analysis_view == AnalysisView::Video {
                if let Some(trace) = store.active_prediction() {
                    return Some(trace_note(trace.page));
                }
                if tab.video_focus.comparison.is_none()
                    && tab.video_focus.graph.is_none()
                    && store
                        .active_decode_state()
                        .and_then(DecodeState::frame)
                        .is_some_and(|f| f.blocks.is_some())
                    && let Some(note) = overlay_note(self.overlay)
                {
                    return Some(note);
                }
            }
        }
        Some(tab.context_guide())
    }
}

impl Render for GuideStrip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(note) = self.guide(self.services.engine.read(cx)) else {
            return div().into_any_element();
        };
        guide_note(note.title, note.body).into_any_element()
    }
}

fn note(title: &'static str, body: &'static str) -> ContextGuide {
    ContextGuide {
        title,
        body: body.into(),
    }
}

fn comparison(mode: SyncMode) -> ContextGuide {
    match mode {
        SyncMode::Off => note(
            "独立定位",
            "A 和 B 各自保留当前位置。选择共同的时钟，逐帧浏览 A 时就能在 B 中找到时间最接近的记录。",
        ),
        SyncMode::Pts => note(
            "按呈现时间对齐",
            "在 B 中匹配相同媒体类型、PTS 最接近的帧。B − A 为正值，表示匹配帧在 B 中更晚呈现。",
        ),
        SyncMode::Dts => note(
            "按解码时间对齐",
            "在 B 中匹配相同媒体类型、DTS 最接近的帧。帧重排可能使它们的呈现时间不同。",
        ),
        SyncMode::ArrivalUs => note(
            "按接收时间对齐",
            "使用接收端记录的时钟，在 B 中找到到达时间最接近的包。差值按包计算，每个分片都有自己的接收时间。",
        ),
        SyncMode::FrameIndex => note(
            "按记录编号对齐",
            "在 B 中选择编号相同的记录，最多到 B 的最后一条。相同编号的记录可能属于不同的轨道，时间也可能不同。",
        ),
    }
}

fn overlay_note(mode: BlockOverlay) -> Option<ContextGuide> {
    Some(match mode {
        BlockOverlay::Off => return None,
        BlockOverlay::Motion => note(
            "运动矢量",
            "箭头从当前取样点指向预测来源。圆点表示零位移。全图按屏幕间距取样，锁定像素后读取该 4×4 单元的精确值。",
        ),
        BlockOverlay::Grid => note(
            "编码块",
            "点击像素可以锁定所在的块。放大画面便于分辨边界，显示边界不会改变解码采样值。",
        ),
        BlockOverlay::Qp => note(
            "量化参数 QP",
            "QP 越大，通常量化越粗。蓝色表示较低的亮度 QP，红色表示较高的值。点击像素可读取所在块的准确值。",
        ),
        BlockOverlay::References => note(
            "参考列表",
            "颜色标出每个已测单元使用的预测列表。同一个单元可以同时使用 L0 和 L1。展开引用图可以找到具体来源。",
        ),
        BlockOverlay::Prediction => note(
            "预测模式",
            "帧内预测使用当前图像的相邻像素，帧间预测使用参考图像。跳过块也可能含有预测出的细节。",
        ),
    })
}

fn trace_note(page: TracePage) -> ContextGuide {
    match page {
        TracePage::Prediction => note(
            "预测",
            "从当前采样出发，查看编码决策和参考坐标如何决定预测值。参考位置落在分数像素时需要插值。",
        ),
        TracePage::Reconstruction => note(
            "重建",
            "解码器把带符号的残差加到预测值上，再将结果限制在合法范围内。可以对照各矩阵中同一位置的数值。",
        ),
        TracePage::Filters => note(
            "环路滤波",
            "对比每一步滤波前后的同一采样。即使滤波读取了相邻像素，输出值也可能保持不变。",
        ),
        TracePage::Dependencies => note(
            "采样依赖",
            "每条连线都代表解码步骤实际读取的一项输入。尚未展开的分支可以按需重放，继续追踪它的来源。",
        ),
    }
}
