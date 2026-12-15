//! Layer filters are shared by the syntax tree and the source-order strip.
//! Neither the byte address domain nor the capture policy changes here.
use analyzer_app::{AppCommand, SyntaxLayer, SyntaxLayers, SyntaxScope};
use gpui::{Div, ParentElement as _, Styled as _, div, px};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{design::colors, stores::AppServices};

pub enum LayerPicker {
    Interleave,
    Tree { hidden_selection: bool },
}

impl LayerPicker {
    pub fn render(
        self,
        services: &AppServices,
        scope: SyntaxScope,
        available: SyntaxLayers,
    ) -> Div {
        let active = scope.layers.effective(available);
        let mut group = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(2.))
            .rounded(px(6.))
            .p(px(2.))
            .bg(colors::bg_canvas());
        let set = |button: Button, selected: bool, next: Option<SyntaxScope>| {
            let svc = services.clone();
            button
                .xsmall()
                .ghost()
                .selected(selected)
                .toggled(selected)
                .disabled(next.is_none())
                .on_click(move |_, w, cx| {
                    if let Some(value) = next {
                        svc.dispatch(AppCommand::SetSyntaxScope(value), Some(w), cx);
                    }
                })
        };
        // Path mode deliberately traverses every layer. Its exit restores
        // the saved preferences, so do not offer conflicting switches.
        let path = matches!(self, Self::Tree { .. }) && scope.path_only;
        for layer in SyntaxLayer::ALL {
            if path {
                break;
            }
            if !available.contains(layer) {
                continue;
            }
            let shown = active.contains(layer);
            let next = scope.layers.toggled(layer, available);
            let label = layer.label();
            let title = if next.is_none() {
                "Keep at least one available layer visible".to_string()
            } else {
                format!(
                    "{} {label} in Timing and Bitstream. Captured bytes stay available.",
                    if shown { "Hide" } else { "Show" }
                )
            };
            group = group.child(set(
                Button::new(("syntax-layer", layer as usize))
                    .label(label)
                    .accessibility_label(format!("Visible layers · {label}"))
                    .tooltip(title),
                shown,
                next.map(|layers| SyntaxScope {
                    layers,
                    path_only: false,
                }),
            ));
        }
        if let Self::Tree { hidden_selection } = self {
            group = group.child(set(
                Button::new("syntax-path-only")
                    .label(if path { "Path · Show tree" } else { "Path" })
                    .accessibility_label("Selected field path only")
                    .tooltip(if path {
                        "Return to the tree with the previous layer filters"
                    } else {
                        "Isolate the selected field and its ancestors across layers"
                    }),
                scope.path_only,
                Some(SyntaxScope {
                    path_only: !scope.path_only,
                    ..scope
                }),
            ));
            if hidden_selection {
                let svc = services.clone();
                group = group.child(
                    Button::new("show-hidden-field")
                        .xsmall()
                        .outline()
                        .label("Reveal field")
                        .tooltip("Reveal the selected field and its parent branches")
                        .on_click(move |_, w, cx| {
                            svc.dispatch(AppCommand::RevealSyntaxField, Some(w), cx)
                        }),
                );
            }
        }
        group
    }
}
