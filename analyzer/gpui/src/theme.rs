use gpui::{Hsla, rgb, rgba};

#[inline]
pub fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

#[inline]
pub fn ca(hex_rgba: u32) -> Hsla {
    rgba(hex_rgba).into()
}

pub mod colors {
    use gpui::Hsla;

    use super::{c, ca};

    pub fn bg_canvas() -> Hsla {
        c(0x09090b)
    }
    pub fn bg_panel() -> Hsla {
        c(0x111114)
    }
    pub fn bg_surface() -> Hsla {
        c(0x18181b)
    }
    pub fn bg_elevated() -> Hsla {
        c(0x27272a)
    }
    pub fn border() -> Hsla {
        c(0x27272a)
    }
    pub fn border_bright() -> Hsla {
        c(0x3f3f46)
    }
    pub fn text_primary() -> Hsla {
        c(0xf4f4f5)
    }
    pub fn text_secondary() -> Hsla {
        c(0xa1a1aa)
    }
    pub fn text_muted() -> Hsla {
        c(0x71717a)
    }

    pub fn accent_blue() -> Hsla {
        c(0x3b82f6)
    }
    pub fn accent_blue_dim() -> Hsla {
        ca(0x3b82f630)
    }
    pub fn keyframe_indigo() -> Hsla {
        c(0x6366f1)
    }
    pub fn delta_slate() -> Hsla {
        c(0x52525b)
    }
    pub fn audio_emerald() -> Hsla {
        c(0x10b981)
    }
    pub fn config_cyan() -> Hsla {
        c(0x06b6d4)
    }
    pub fn warn_amber() -> Hsla {
        c(0xf59e0b)
    }
    pub fn warn_amber_dim() -> Hsla {
        ca(0xf59e0b2e)
    }
    pub fn error_crimson() -> Hsla {
        c(0xef4444)
    }
    pub fn error_crimson_dim() -> Hsla {
        ca(0xef444433)
    }
    pub fn ebsp_purple() -> Hsla {
        c(0xa855f7)
    }
    pub fn ebsp_purple_dim() -> Hsla {
        ca(0xa855f738)
    }
}

/// Apply crisp dark-workbench contrast tokens to `gpui-component` so selected tabs, active
/// buttons in `ButtonGroup`s, and primary actions stand out cleanly on dark panels.
pub fn apply_yams_theme(cx: &mut gpui::App) {
    gpui_kit::component::theme::Theme::update(cx, |theme| {
        theme.colors.primary = colors::accent_blue();
        theme.colors.primary_hover = c(0x2563eb);
        theme.colors.primary_active = c(0x1d4ed8);
        theme.colors.primary_foreground = colors::text_primary();
        theme.colors.secondary = colors::bg_surface();
        theme.colors.secondary_hover = colors::bg_elevated();
        theme.colors.secondary_active = c(0x1e3a5f);
        theme.colors.secondary_foreground = colors::text_primary();
        theme.colors.tab_active = c(0x1e3a5f);
        theme.colors.tab_active_foreground = colors::text_primary();
        theme.colors.tab_foreground = colors::text_secondary();
        theme.colors.ring = colors::accent_blue();
    });
}
