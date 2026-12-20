use std::sync::Arc;

use analyzer_core::{DiagnosticSeverity, FrameKind, InspectTarget, SubUnitKind};
use gpui::Hsla;

use crate::design::colors;

/// Cross-zone visual tokens (badge label, accent foreground, subtle background fill).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VisualToken {
    pub badge: &'static str,
    pub accent: Hsla,
    pub surface: Hsla,
}

/// Entity descriptor queried against [`VisualStyleResolver`] by the timeline, record list and inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StyleTarget<'a> {
    Frame {
        kind: FrameKind,
        severity: Option<DiagnosticSeverity>,
        is_propagated: bool,
    },
    SubUnit(&'a SubUnitKind, analyzer_core::UnitProfile),
    #[allow(dead_code)]
    Inspect(InspectTarget, analyzer_core::SyntaxProfile),
}

/// Extensible rule allowing structure-specific styling overrides without modifying panels.
pub trait VisualStyleRule: Send + Sync {
    fn resolve(&self, target: &StyleTarget<'_>) -> Option<VisualToken>;
}

/// Registry-backed style resolver checking override rules first, then falling back to default
/// semantic theme tokens.
#[derive(Default)]
pub struct VisualStyleResolver {
    rules: Vec<Arc<dyn VisualStyleRule>>,
}

impl VisualStyleResolver {
    #[allow(dead_code)]
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn register_rule(&mut self, rule: Arc<dyn VisualStyleRule>) {
        self.rules.push(rule);
    }

    pub fn resolve(&self, target: &StyleTarget<'_>) -> VisualToken {
        for rule in self.rules.iter().rev() {
            if let Some(tok) = rule.resolve(target) {
                return tok;
            }
        }
        default_visual_token(target)
    }
}

fn default_visual_token(target: &StyleTarget<'_>) -> VisualToken {
    match target {
        StyleTarget::Frame {
            kind,
            severity,
            is_propagated,
        } => {
            if *severity == Some(DiagnosticSeverity::Error) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::danger(),
                    surface: colors::danger_dim(),
                }
            } else if *is_propagated || *severity == Some(DiagnosticSeverity::Warning) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::warning(),
                    surface: colors::warning_dim(),
                }
            } else if *severity == Some(DiagnosticSeverity::Info) {
                VisualToken {
                    badge: kind.short_badge(),
                    accent: colors::config(),
                    surface: colors::bg_panel(),
                }
            } else {
                match kind {
                    FrameKind::VideoKey => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::keyframe(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::VideoDelta => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::delta(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Audio => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::audio(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Config => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::config(),
                        surface: colors::bg_panel(),
                    },
                    FrameKind::Unit | FrameKind::Script | FrameKind::Signaling => VisualToken {
                        badge: kind.short_badge(),
                        accent: colors::field(),
                        surface: colors::bg_panel(),
                    },
                }
            }
        }
        StyleTarget::SubUnit(_, profile) => {
            use analyzer_core::UnitRole;
            let badge = profile.badge;
            let accent = match profile.role {
                UnitRole::Configuration => colors::config(),
                UnitRole::Nal | UnitRole::Obu | UnitRole::Video => colors::keyframe(),
                UnitRole::Audio => colors::audio(),
                UnitRole::Control => colors::warning(),
                UnitRole::Packet => colors::field(),
                UnitRole::Metadata => colors::text_secondary(),
                UnitRole::Data => colors::text_muted(),
            };
            VisualToken {
                badge,
                accent,
                surface: colors::bg_elevated(),
            }
        }
        StyleTarget::Inspect(_, profile) => {
            let badge = profile.badge;
            VisualToken {
                badge,
                accent: colors::field(),
                surface: colors::bg_surface(),
            }
        }
    }
}
