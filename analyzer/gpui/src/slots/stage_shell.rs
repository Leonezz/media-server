use gpui::{AnyElement, App, IntoElement, ParentElement, RenderOnce, Styled, Window, div};
use smallvec::SmallVec;

use crate::components::PanelHeader;

/// Composable extension target inside Zone 3 [`StageShell`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum StageSlotLocation {
    HeaderLeft,
    HeaderRight,
    Overlay,
    Footer,
}

/// Optional UI widget contributed by a [`crate::presenters::StageContributor`] into a specific
/// [`StageSlotLocation`].
pub struct StageSlotContribution {
    pub location: StageSlotLocation,
    pub element: AnyElement,
}

impl StageSlotContribution {
    #[allow(dead_code)]
    pub fn new(location: StageSlotLocation, element: impl IntoElement) -> Self {
        Self {
            location,
            element: element.into_any_element(),
        }
    }
}

/// Zone 3 Stage container enforcing uniform header, flexible main viewport (plus layered
/// overlays), and stacked footer slots.
#[derive(IntoElement)]
pub struct StageShell {
    header_left: SmallVec<[AnyElement; 4]>,
    header_right: SmallVec<[AnyElement; 4]>,
    body: AnyElement,
    overlays: SmallVec<[AnyElement; 2]>,
    footers: SmallVec<[AnyElement; 2]>,
}

impl StageShell {
    pub fn new(body: impl IntoElement) -> Self {
        Self {
            header_left: SmallVec::new(),
            header_right: SmallVec::new(),
            body: body.into_any_element(),
            overlays: SmallVec::new(),
            footers: SmallVec::new(),
        }
    }

    pub fn header_left(mut self, element: impl IntoElement) -> Self {
        self.header_left.push(element.into_any_element());
        self
    }

    pub fn header_right(mut self, element: impl IntoElement) -> Self {
        self.header_right.push(element.into_any_element());
        self
    }

    pub fn footer(mut self, element: impl IntoElement) -> Self {
        self.footers.push(element.into_any_element());
        self
    }

    pub fn with_contributions(mut self, contributions: Vec<StageSlotContribution>) -> Self {
        for c in contributions {
            match c.location {
                StageSlotLocation::HeaderLeft => self.header_left.push(c.element),
                StageSlotLocation::HeaderRight => self.header_right.push(c.element),
                StageSlotLocation::Overlay => self.overlays.push(c.element),
                StageSlotLocation::Footer => self.footers.push(c.element),
            }
        }
        self
    }
}

impl RenderOnce for StageShell {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut header = PanelHeader::new().scrollable();
        for el in self.header_left {
            header = header.left(el);
        }
        for el in self.header_right {
            header = header.right(el);
        }

        let mut viewport = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(self.body);
        for overlay in self.overlays {
            viewport = viewport.child(overlay);
        }

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(viewport)
            .children(self.footers)
    }
}
