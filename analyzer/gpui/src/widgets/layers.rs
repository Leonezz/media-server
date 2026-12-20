//! Layer filters are shared by the syntax tree and the source-order strip.
//! Neither the byte address domain nor the capture policy changes here.
use analyzer_app::{AppCommand, SyntaxLayer, SyntaxLayers, SyntaxScope};
use gpui::{Div, ParentElement as _, Styled as _, div};
use gpui_kit::component::{Disableable as _, Sizable as _, checkbox::Checkbox};
use rust_i18n::t;

use crate::{design::metrics, stores::AppServices};

pub fn controls(services: &AppServices, scope: SyntaxScope, available: SyntaxLayers) -> Div {
    let active = scope.layers.effective(available);
    let mut group = div().flex_none().flex().items_center().gap(metrics().gap);
    for layer in SyntaxLayer::ALL {
        if !available.contains(layer) {
            continue;
        }
        let shown = active.contains(layer);
        let next = scope.layers.toggled(layer, available);
        let label = layer.label();
        let title = if next.is_none() {
            t!("layer_last").into()
        } else {
            t!(
                "layer_toggle",
                action = if shown {
                    t!("filter_bar_hide")
                } else {
                    t!("workbench_show")
                },
                layer = label
            )
            .into_owned()
        };
        let svc = services.clone();
        group = group.child(
            Checkbox::new(("syntax-layer", layer as usize))
                .small()
                .label(gpui::SharedString::from(label.clone()))
                .checked(shown)
                .disabled(next.is_none())
                .accessibility_label(t!("layer_show", layer = label).into_owned())
                .tooltip(title)
                .on_click(move |_, w, cx| {
                    if let Some(layers) = next {
                        svc.dispatch(
                            AppCommand::SetSyntaxScope(SyntaxScope {
                                layers,
                                path_only: false,
                            }),
                            Some(w),
                            cx,
                        );
                    }
                }),
        );
    }
    group
}
