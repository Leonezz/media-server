use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    sync::Arc,
};

use analyzer_app::InspectorDataMode;
use analyzer_app::StageDataKind;
use analyzer_core::{ByteSource, InspectView, PayloadKind};
use gpui::{AnyElement, App, Global, ScrollHandle, UniformListScrollHandle, Window};
use wire_codec::SyntaxNode;

use crate::{
    presenters::{
        contributor::StageContributor,
        inspector::{HexAsciiPresenter, RawTextPresenter},
        stage::{
            AudioStagePresenter, ConfigStagePresenter, FlowStagePresenter, MessageStagePresenter,
            TelemetryStagePresenter, VideoStagePresenter,
        },
        style::{VisualStyleResolver, VisualStyleRule},
        timeline::{TimelineLanePresenter, UnifiedCanvasLane},
    },
    slots::StageSlotContribution,
    stores::AppServices,
};

/// Context passed into any injected [`StagePresenter`] or [`StageContributor`].
pub struct StageRenderContext<'a> {
    pub services: &'a AppServices,
    pub stage: &'a StageDataKind,
}

/// Extension point for rendering Zone 3 Stage cards (Video, Audio, Config, Transport, Signaling, Telemetry,
/// Flow, etc.) inside [`crate::slots::StageShell`].
pub trait StagePresenter: Send + Sync {
    fn key(&self) -> &'static str;
    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

/// Context passed into any injected [`InspectorPresenter`] for Zone 4's data/wire pane.
pub struct InspectorRenderContext<'a> {
    pub services: &'a AppServices,
    pub view: &'a InspectView,
    pub base_addr: usize,
    pub display_source: ByteSource,
    pub display_base: usize,
    pub layer_local_range: Range<usize>,
    pub hex_scroll_handle: &'a UniformListScrollHandle,
    pub text_scroll_handle: &'a ScrollHandle,
    pub selected_node: Option<&'a SyntaxNode>,
    /// Local byte picked by the user, independent of the enclosing field span.
    pub selected_byte: Option<usize>,
    /// Local byte to reveal on this paint only.
    pub reveal_byte: Option<usize>,
    pub ebsp_set: &'a HashSet<u32>,
}

/// Extension point for rendering Zone 4's byte/text view (`HexAscii`, `RawText`).
pub trait InspectorPresenter: Send + Sync {
    fn key(&self) -> &'static str;
    fn render(
        &self,
        ctx: &InspectorRenderContext<'_>,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement;
}

/// Global presenter & style registry decoupling Zone Panels from concrete codecs, lanes, and
/// structure-specific customizations.
#[derive(Default)]
pub struct PresenterRegistry {
    stages: HashMap<&'static str, Arc<dyn StagePresenter>>,
    inspectors: HashMap<&'static str, Arc<dyn InspectorPresenter>>,
    timeline_lanes: Vec<Arc<dyn TimelineLanePresenter>>,
    stage_contributors: Vec<Arc<dyn StageContributor>>,
    pub style: VisualStyleResolver,
}

impl Global for PresenterRegistry {}

impl PresenterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn install_defaults(cx: &mut App) {
        cx.set_global(Self::with_defaults());
    }

    pub fn with_defaults() -> Self {
        let mut reg = Self::new();
        reg.register_stage(Arc::new(VideoStagePresenter));
        reg.register_stage(Arc::new(AudioStagePresenter));
        reg.register_stage(Arc::new(ConfigStagePresenter));
        reg.register_stage(Arc::new(MessageStagePresenter::Metadata));
        reg.register_stage(Arc::new(MessageStagePresenter::Transport));
        reg.register_stage(Arc::new(MessageStagePresenter::Signaling));
        reg.register_stage(Arc::new(TelemetryStagePresenter));
        reg.register_stage(Arc::new(FlowStagePresenter));

        reg.register_inspector(Arc::new(HexAsciiPresenter));
        reg.register_inspector(Arc::new(RawTextPresenter));

        reg.register_timeline_lane(Arc::new(UnifiedCanvasLane));
        reg
    }

    pub fn register_stage(&mut self, presenter: Arc<dyn StagePresenter>) {
        self.stages.insert(presenter.key(), presenter);
    }

    pub fn register_inspector(&mut self, presenter: Arc<dyn InspectorPresenter>) {
        self.inspectors.insert(presenter.key(), presenter);
    }

    pub fn register_timeline_lane(&mut self, lane: Arc<dyn TimelineLanePresenter>) {
        self.timeline_lanes.push(lane);
    }

    #[allow(dead_code)]
    pub fn register_stage_contributor(&mut self, contributor: Arc<dyn StageContributor>) {
        self.stage_contributors.push(contributor);
    }

    #[allow(dead_code)]
    pub fn register_style_rule(&mut self, rule: Arc<dyn VisualStyleRule>) {
        self.style.register_rule(rule);
    }

    pub fn stage_for(&self, stage: &StageDataKind) -> Option<Arc<dyn StagePresenter>> {
        let key = match stage {
            StageDataKind::Video { .. } => "video",
            StageDataKind::Audio { .. } => "audio",
            StageDataKind::Config { .. } => "config",
            StageDataKind::Metadata { .. } => "metadata",
            StageDataKind::Transport { .. } => "transport",
            StageDataKind::Signaling { .. } => "signaling",
            StageDataKind::Telemetry { .. } => "telemetry",
            StageDataKind::Flow { .. } => "flow",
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

    pub fn timeline_lanes(&self) -> Vec<Arc<dyn TimelineLanePresenter>> {
        self.timeline_lanes.clone()
    }

    pub fn stage_contributors(&self) -> Vec<Arc<dyn StageContributor>> {
        self.stage_contributors.clone()
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::{FrameKind, InspectTarget};
    use gpui::div;

    use super::*;
    use crate::{
        presenters::style::{StyleTarget, VisualToken},
        slots::{LaneHeightSpec, stage_shell::StageSlotLocation},
        theme::colors,
    };

    struct StubH264ColorRule;
    impl VisualStyleRule for StubH264ColorRule {
        fn resolve(&self, target: &StyleTarget<'_>) -> Option<VisualToken> {
            match target {
                StyleTarget::Inspect(InspectTarget::H264Nalu) => Some(VisualToken {
                    badge: "NALU*",
                    accent: colors::ebsp_purple(),
                    surface: colors::ebsp_purple_dim(),
                }),
                _ => None,
            }
        }
    }

    struct StubContributor;
    impl StageContributor for StubContributor {
        fn id(&self) -> &'static str {
            "stub.badge"
        }

        fn contribute(
            &self,
            _ctx: &StageRenderContext<'_>,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Vec<StageSlotContribution> {
            vec![StageSlotContribution::new(
                StageSlotLocation::HeaderRight,
                div(),
            )]
        }
    }

    struct StubLane;
    impl TimelineLanePresenter for StubLane {
        fn key(&self) -> &'static str {
            "stub.lane"
        }

        fn height(&self) -> LaneHeightSpec {
            LaneHeightSpec::Fixed(gpui::px(12.))
        }

        fn is_visible(&self, _ctx: &crate::presenters::TimelineLaneContext<'_>) -> bool {
            true
        }

        fn render(
            &self,
            _ctx: &crate::presenters::TimelineLaneContext<'_>,
            _window: &mut Window,
            _cx: &App,
        ) -> AnyElement {
            gpui::IntoElement::into_any_element(div())
        }
    }

    #[test]
    fn default_registry_covers_all_stages_lanes_and_extensions() {
        let mut reg = PresenterRegistry::with_defaults();
        assert_eq!(reg.timeline_lanes().len(), 1);

        let dummy_video = StageDataKind::Video {
            frame_id: analyzer_core::FrameId(0),
            meta: analyzer_app::VideoMetaSummary {
                codec: "H264".into(),
                kind_badge: "KEY",
                dimensions: None,
                dts_ms: 0,
                pts_ms: 0,
                cts_ms: 0,
                byte_len: 10,
                gop_index: 0,
            },
        };
        assert_eq!(reg.stage_for(&dummy_video).unwrap().key(), "video");

        let transport = StageDataKind::Transport {
            id: analyzer_core::TransportId(0),
            direction: "Server → Client",
            protocol: "HTTP".into(),
            headline: "Chunk #1".into(),
            sections: vec![],
            preview: None,
        };
        assert_eq!(reg.stage_for(&transport).unwrap().key(), "transport");
        let signaling = StageDataKind::Signaling {
            direction: analyzer_app::SignalingDirection::ServerToClient,
            protocol: "RTSP".into(),
            headline: "RTSP 200".into(),
            sections: vec![],
            preview: None,
        };
        assert_eq!(reg.stage_for(&signaling).unwrap().key(), "signaling");

        let dummy_telem = StageDataKind::Telemetry {
            title: "t".into(),
            subtitle: "s".into(),
            sections: vec![],
            series: vec![],
        };
        assert_eq!(reg.stage_for(&dummy_telem).unwrap().key(), "telemetry");

        let dummy_flow = StageDataKind::Flow {
            title: "f".into(),
            subtitle: "s".into(),
            steps: vec![],
        };
        assert_eq!(reg.stage_for(&dummy_flow).unwrap().key(), "flow");
        assert!(reg.stage_for(&StageDataKind::Empty { hint: "" }).is_none());

        // Style override + fallback
        let base_key = reg.style.resolve(&StyleTarget::Frame {
            kind: FrameKind::VideoKey,
            severity: None,
            is_propagated: false,
        });
        assert_eq!(base_key.badge, "KEY");
        for (severity, accent) in [
            (
                analyzer_core::DiagnosticSeverity::Warning,
                colors::warn_amber(),
            ),
            (
                analyzer_core::DiagnosticSeverity::Error,
                colors::error_crimson(),
            ),
            (
                analyzer_core::DiagnosticSeverity::Info,
                colors::config_cyan(),
            ),
        ] {
            let token = reg.style.resolve(&StyleTarget::Frame {
                kind: FrameKind::VideoDelta,
                severity: Some(severity),
                is_propagated: false,
            });
            assert_eq!(token.accent, accent);
        }

        reg.register_style_rule(Arc::new(StubH264ColorRule));
        let overridden = reg
            .style
            .resolve(&StyleTarget::Inspect(InspectTarget::H264Nalu));
        assert_eq!(overridden.badge, "NALU*");

        // Extension hooks register cleanly without touching panel shells
        reg.register_stage_contributor(Arc::new(StubContributor));
        reg.register_timeline_lane(Arc::new(StubLane));
        assert_eq!(reg.stage_contributors().len(), 1);
        assert_eq!(reg.timeline_lanes().len(), 2);
    }
}
