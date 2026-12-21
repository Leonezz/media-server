//! The desktop app and the standalone gallery use the same design tokens.
//! GPUI renders views, text runs and canvas closures on the UI thread. Keep
//! this small, copyable palette there, never in an analysis session or worker.
use std::{cell::Cell, time::Duration};

use gpui::{App, Hsla, Pixels, WindowAppearance, px, rgb, rgba};
use gpui_kit::component::theme::{Theme, ThemeMode};
use serde::{Deserialize, Serialize};

pub mod colors;
pub mod layout;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    #[default]
    System,
    Light,
    Dark,
}

impl Scheme {
    fn is_light(self, system: WindowAppearance) -> bool {
        match self {
            Self::System => matches!(
                system,
                WindowAppearance::Light | WindowAppearance::VibrantLight
            ),
            Self::Light => true,
            Self::Dark => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Density {
    Compact,
    #[default]
    Standard,
    Comfortable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextSize {
    #[default]
    Standard,
    Large,
    ExtraLarge,
}

impl TextSize {
    pub fn factor(self) -> f32 {
        match self {
            Self::Standard => 1.,
            Self::Large => 1.10,
            Self::ExtraLarge => 1.25,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Accent {
    #[default]
    Teal,
    Azure,
    Plum,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub scheme: Scheme,
    pub accent: Accent,
    pub density: Density,
    pub text_size: TextSize,
    pub high_contrast: bool,
    pub reduce_motion: bool,
}

thread_local! {
    static APPEARANCE: Cell<Appearance> = Cell::new(Appearance::default());
    static SYSTEM_APPEARANCE: Cell<WindowAppearance> = Cell::new(WindowAppearance::default());
}

pub fn current() -> Appearance {
    APPEARANCE.get()
}

pub fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

pub fn ca(hex_rgba: u32) -> Hsla {
    rgba(hex_rgba).into()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Metrics {
    pub row: Pixels,
    pub toolbar: Pixels,
    pub font: Pixels,
    pub small: Pixels,
    pub gap: Pixels,
    pub padding: Pixels,
    pub heading: Pixels,
    pub title: Pixels,
    pub control: Pixels,
    pub icon: Pixels,
    pub masthead: Pixels,
    pub navigation: Pixels,
    pub status: Pixels,
}

pub fn metrics() -> Metrics {
    current().metrics()
}

impl Density {
    pub fn metrics(self) -> Metrics {
        let (row, toolbar, font, small, gap, padding) = match self {
            Self::Compact => (24., 34., 12., 11.5, 6., 10.),
            Self::Standard => (28., 38., 13., 12., 8., 13.),
            Self::Comfortable => (33., 42., 14., 12.5, 10., 15.),
        };
        Metrics {
            row: px(row),
            toolbar: px(toolbar),
            font: px(font),
            small: px(small),
            gap: px(gap),
            padding: px(padding),
            heading: px(font + 2.),
            title: px(font + 7.),
            control: px(row + 2.),
            icon: px(font + 3.),
            masthead: px(toolbar + 12.),
            navigation: px(toolbar + 4.),
            status: px(toolbar - 2.),
        }
    }
}

impl Appearance {
    /// Scale text independently of spacing. Virtual rows must also grow or
    /// adjacent glyphs and hit targets overlap in the compact layout.
    pub fn metrics(self) -> Metrics {
        let mut m = self.density.metrics();
        let scale = self.text_size.factor();
        m.row = (m.row * scale).ceil();
        m.toolbar = (m.toolbar * scale).ceil();
        m.font *= scale;
        m.small *= scale;
        m.heading *= scale;
        m.title *= scale;
        m.icon = (m.icon * scale).ceil();
        m.control = (m.control * scale).ceil();
        m.masthead = (m.masthead * scale).ceil();
        m.navigation = (m.navigation * scale).ceil();
        m.status = (m.status * scale).ceil();
        m
    }

    pub fn apply(self, cx: &mut App) {
        self.apply_for(cx.window_appearance(), cx);
    }

    pub fn apply_for(self, system: WindowAppearance, cx: &mut App) {
        SYSTEM_APPEARANCE.set(system);
        APPEARANCE.set(self);
        let geometry = self.metrics();
        Theme::change(
            if self.scheme.is_light(system) {
                ThemeMode::Light
            } else {
                ThemeMode::Dark
            },
            None,
            cx,
        );
        Theme::update(cx, |theme| {
            theme.radius = px(6.);
            theme.font_size = geometry.font + px(3.) * self.text_size.factor();
            theme.mono_font_size = geometry.small;
            theme.motion = Default::default();
            if self.reduce_motion {
                theme.motion.duration_fast = Duration::ZERO;
                theme.motion.duration_normal = Duration::ZERO;
                theme.motion.duration_slow = Duration::ZERO;
            }
            let t = &mut theme.colors;
            t.background = colors::bg_panel();
            t.foreground = colors::text_primary();
            t.border = colors::border();
            t.primary = colors::accent();
            t.primary_hover = t.primary.blend(colors::text_primary().opacity(0.10));
            t.primary_active = t.primary.blend(colors::text_primary().opacity(0.18));
            t.primary_foreground = colors::on_accent();
            // The kit resolves control states from button-specific tokens.
            t.button_primary = t.primary;
            t.button_primary_hover = t.primary_hover;
            t.button_primary_active = t.primary_active;
            t.button_primary_foreground = t.primary_foreground;
            t.button = colors::bg_panel();
            t.button_foreground = colors::text_primary();
            t.button_hover = colors::bg_surface();
            t.button_active = colors::bg_elevated();
            t.input = t.border;
            t.secondary = colors::bg_surface();
            t.secondary_hover = colors::bg_elevated();
            t.secondary_active = colors::selected();
            t.secondary_foreground = colors::text_primary();
            t.tab_active = colors::selected();
            t.tab_active_foreground = colors::accent();
            t.tab_foreground = colors::text_secondary();
            t.ring = colors::accent();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptation_changes_geometry_and_preserves_media_colors_across_accents() {
        assert_eq!(
            [Density::Compact, Density::Standard, Density::Comfortable].map(|d| d.metrics().row),
            [px(24.), px(28.), px(33.)]
        );
        let original = current();
        for density in [Density::Compact, Density::Standard, Density::Comfortable] {
            let base = density.metrics();
            let large = Appearance {
                density,
                text_size: TextSize::ExtraLarge,
                ..original
            }
            .metrics();
            assert_eq!(large.padding, base.padding);
            assert_eq!(large.font, base.font * 1.25);
            assert!(large.row >= base.row * 1.25);
        }
        for scheme in [Scheme::Light, Scheme::Dark] {
            APPEARANCE.set(Appearance { scheme, ..original });
            let key = colors::keyframe();
            let accent = colors::accent();
            APPEARANCE.set(Appearance {
                accent: Accent::Plum,
                ..current()
            });
            assert_ne!(accent, colors::accent());
            assert_eq!(key, colors::keyframe());
            assert_ne!(colors::text_primary(), colors::bg_panel());
        }
        APPEARANCE.set(original);
    }

    #[test]
    fn only_the_system_scheme_tracks_the_platform() {
        for appearance in [
            WindowAppearance::Light,
            WindowAppearance::VibrantLight,
            WindowAppearance::Dark,
            WindowAppearance::VibrantDark,
        ] {
            assert!(Scheme::Light.is_light(appearance));
            assert!(!Scheme::Dark.is_light(appearance));
            assert_eq!(
                Scheme::System.is_light(appearance),
                matches!(
                    appearance,
                    WindowAppearance::Light | WindowAppearance::VibrantLight
                )
            );
        }
    }
}
