//! Layer filters are shared by the syntax tree and the source-order strip.
//! Neither the byte address domain nor the capture policy changes here.
use analyzer_app::{AppCommand, SyntaxLayer, SyntaxLayers, SyntaxScope};
use gpui::{Div, ParentElement as _, Styled as _, div};
use gpui_kit::component::{Disableable as _, Sizable as _, checkbox::Checkbox};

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
        let label = match layer {
            SyntaxLayer::Transport => "传输",
            SyntaxLayer::Container => "容器",
            SyntaxLayer::Codec => "编码",
        };
        let title = if next.is_none() {
            "至少保留一个可用层".into()
        } else {
            format!(
                "在时序和码流中{}{}层，保留原始字节",
                if shown { "隐藏" } else { "显示" },
                label
            )
        };
        let svc = services.clone();
        group = group.child(
            Checkbox::new(("syntax-layer", layer as usize))
                .small()
                .label(label)
                .checked(shown)
                .disabled(next.is_none())
                .accessibility_label(format!("显示{label}层"))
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
