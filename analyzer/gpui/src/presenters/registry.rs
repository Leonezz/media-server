use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use analyzer_app::InspectorDataMode;
use analyzer_core::{InspectView, PayloadKind, StageDataKind};
use gpui::{AnyElement, App, Global, Window};
use wire_codec::{BitSpan, SyntaxNode};

use crate::{
    presenters::{
        inspector::{BitLensPresenter, HexAsciiPresenter, RawTextPresenter},
        stage::{
            AudioStagePresenter, ConfigStagePresenter, SignalingStagePresenter, VideoStagePresenter,
        },
    },
    stores::AppServices,
};

/// Context passed into any injected [`StagePresenter`].
pub struct StageRenderContext<'a> {
    pub services: &'a AppServices,
    pub stage: &'a StageDataKind,
}

/// Extension point for rendering Zone 3 Stage cards (Video, Audio, Config, Signaling, etc.).
pub trait StagePresenter: Send + Sync {
    fn key(&self) -> &'static str;
    fn render(&self, ctx: &StageRenderContext<'_>, window: &mut Window, cx: &mut App)
    -> AnyElement;
}

/// Context passed into any injected [`InspectorPresenter`] for Zone 4's data/wire pane.
pub struct InspectorRenderContext<'a> {
    pub services: &'a AppServices,
    pub view: &'a InspectView,
    pub base_addr: usize,
    pub selected_node: Option<&'a SyntaxNode>,
    pub highlight_span: Option<BitSpan>,
    pub ebsp_set: &'a HashSet<u32>,
}

/// Extension point for rendering Zone 4's byte/text/bit view (`HexAscii`, `RawText`, `BitLens`).
pub trait InspectorPresenter: Send + Sync {
    fn key(&self) -> &'static str;
    fn render(
        &self,
        ctx: &InspectorRenderContext<'_>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

/// Global presenter registry decoupling Zone 3 Stage & Zone 4 Inspector panels from media/codec types.
#[derive(Default)]
pub struct PresenterRegistry {
    stages: HashMap<&'static str, Arc<dyn StagePresenter>>,
    inspectors: HashMap<&'static str, Arc<dyn InspectorPresenter>>,
}

impl Global for PresenterRegistry {}

impl PresenterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn install_defaults(cx: &mut App) {
        let mut reg = Self::new();
        reg.register_stage(Arc::new(VideoStagePresenter));
        reg.register_stage(Arc::new(AudioStagePresenter));
        reg.register_stage(Arc::new(ConfigStagePresenter));
        reg.register_stage(Arc::new(SignalingStagePresenter));

        reg.register_inspector(Arc::new(HexAsciiPresenter));
        reg.register_inspector(Arc::new(RawTextPresenter));
        reg.register_inspector(Arc::new(BitLensPresenter));
        cx.set_global(reg);
    }

    pub fn register_stage(&mut self, presenter: Arc<dyn StagePresenter>) {
        self.stages.insert(presenter.key(), presenter);
    }

    pub fn register_inspector(&mut self, presenter: Arc<dyn InspectorPresenter>) {
        self.inspectors.insert(presenter.key(), presenter);
    }

    pub fn stage_for(&self, stage: &StageDataKind) -> Option<Arc<dyn StagePresenter>> {
        let key = match stage {
            StageDataKind::Video { .. } => "video",
            StageDataKind::Audio { .. } => "audio",
            StageDataKind::Config { .. } => "config",
            StageDataKind::Signaling { .. } => "signaling",
            StageDataKind::Empty { .. } => return None,
        };
        self.stages.get(key).cloned()
    }

    pub fn inspector_for(
        &self,
        view: &InspectView,
        mode: InspectorDataMode,
    ) -> Option<Arc<dyn InspectorPresenter>> {
        let key = match mode {
            InspectorDataMode::BitLens => "bit_lens",
            InspectorDataMode::ForceHex => "hex_ascii",
            InspectorDataMode::Auto => {
                if view.payload_kind == PayloadKind::TextUtf8 {
                    "raw_text"
                } else {
                    "hex_ascii"
                }
            }
        };
        self.inspectors.get(key).cloned()
    }
}
