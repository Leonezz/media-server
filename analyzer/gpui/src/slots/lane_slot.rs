use gpui::{
    AnyElement, App, IntoElement, ParentElement, Pixels, RenderOnce, Styled, Window, div,
    prelude::FluentBuilder,
};

use crate::theme::colors;

/// Vertical spatial contract for a single Zone 1 Timeline lane.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
pub enum LaneHeightSpec {
    Fixed(Pixels),
    Flex { min: Pixels },
}

/// Standardized Zone 1 Timeline lane wrapper enforcing shared x-axis width, optional top hairline,
/// and consistent height sizing across heterogeneous lane presenters.
#[derive(IntoElement)]
pub struct LaneSlot {
    height: LaneHeightSpec,
    top_divider: bool,
    child: AnyElement,
}

impl LaneSlot {
    pub fn new(height: LaneHeightSpec, child: impl IntoElement) -> Self {
        Self {
            height,
            top_divider: false,
            child: child.into_any_element(),
        }
    }

    pub fn top_divider(mut self, enabled: bool) -> Self {
        self.top_divider = enabled;
        self
    }
}

impl RenderOnce for LaneSlot {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let base = div()
            .w_full()
            .flex()
            .flex_col()
            .when(self.top_divider, |el| {
                el.border_t_1().border_color(colors::border())
            });

        let sized = match self.height {
            LaneHeightSpec::Fixed(h) => base.h(h).flex_shrink_0(),
            LaneHeightSpec::Flex { min } => base.flex_1().min_h(min),
        };

        sized.child(self.child)
    }
}
