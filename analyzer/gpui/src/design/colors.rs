use super::{Accent, c, current};
use gpui::Hsla;

fn pair(light: u32, dark: u32) -> Hsla {
    c(
        if current().scheme.is_light(super::SYSTEM_APPEARANCE.get()) {
            light
        } else {
            dark
        },
    )
}

pub fn bg_canvas() -> Hsla {
    pair(0xebeef2, 0x101318)
}
pub fn bg_panel() -> Hsla {
    pair(0xffffff, 0x191c22)
}
pub fn bg_surface() -> Hsla {
    pair(0xf4f6f8, 0x1f232b)
}
pub fn bg_elevated() -> Hsla {
    pair(0xe7ecf2, 0x2b3039)
}
pub fn deck() -> Hsla {
    pair(0xf4f6f8, 0x14171c)
}
pub fn screen() -> Hsla {
    pair(0x101417, 0x0a0c10)
}

pub fn border() -> Hsla {
    if current().high_contrast {
        pair(0x748091, 0x84909e)
    } else {
        pair(0xdce0e5, 0x30343c)
    }
}
pub fn border_bright() -> Hsla {
    if current().high_contrast {
        text_secondary()
    } else {
        pair(0xb4bfcb, 0x464f5e)
    }
}
pub fn text_primary() -> Hsla {
    if current().high_contrast {
        pair(0x000000, 0xffffff)
    } else {
        pair(0x18202d, 0xebedf0)
    }
}
pub fn text_secondary() -> Hsla {
    if current().high_contrast {
        pair(0x1f2a36, 0xe8eef5)
    } else {
        pair(0x556070, 0xb0b7c2)
    }
}
pub fn text_muted() -> Hsla {
    if current().high_contrast {
        pair(0x384655, 0xc0cbd8)
    } else {
        pair(0x626c7a, 0x979fab)
    }
}

pub fn accent() -> Hsla {
    match current().accent {
        Accent::Teal => pair(0x006f67, 0x5ad8c2),
        Accent::Azure => pair(0x165cc4, 0x84baff),
        Accent::Plum => pair(0x693abd, 0xc5a8ff),
    }
}
pub fn on_accent() -> Hsla {
    pair(
        0xffffff,
        match current().accent {
            Accent::Teal => 0x0d2826,
            Accent::Azure => 0x0a2140,
            Accent::Plum => 0x230b46,
        },
    )
}
pub fn accent_dim() -> Hsla {
    accent().opacity(if current().high_contrast { 0.22 } else { 0.12 })
}
pub fn selected() -> Hsla {
    bg_panel().blend(accent_dim())
}
pub fn field() -> Hsla {
    pair(0x205fbb, 0x8ebaff)
}
pub fn field_dim() -> Hsla {
    field().opacity(0.16)
}
pub fn keyframe() -> Hsla {
    pair(0xa55200, 0xffc17b)
}
pub fn delta() -> Hsla {
    pair(0x205fbb, 0x79abf5)
}
pub fn bidirectional() -> Hsla {
    pair(0x7350b3, 0xae99eb)
}
/// One picture palette for frames, presentation time and the filmstrip.
pub fn picture(badge: &str) -> Hsla {
    match badge {
        "KEY" | "I" | "SI" => keyframe(),
        "P" | "SP" => delta(),
        "B" => bidirectional(),
        _ => text_muted(),
    }
}
pub fn audio() -> Hsla {
    pair(0x0f776c, 0x57cbbb)
}
pub fn config() -> Hsla {
    pair(0x006d82, 0x6dd4ea)
}
pub fn warning() -> Hsla {
    pair(0x995000, 0xecb46d)
}
pub fn warning_dim() -> Hsla {
    warning().opacity(0.14)
}
pub fn danger() -> Hsla {
    pair(0xb02e30, 0xff8e86)
}
pub fn danger_dim() -> Hsla {
    danger().opacity(0.14)
}
pub fn escape() -> Hsla {
    pair(0x783da1, 0xc69cff)
}
pub fn escape_dim() -> Hsla {
    escape().opacity(0.16)
}

/// A selection in a mutually exclusive group is a raised neutral surface.
/// Accents are reserved for actions and the active entity.
pub fn choice() -> Hsla {
    pair(0xffffff, 0x393f49)
}
pub fn rule() -> Hsla {
    if current().high_contrast {
        border()
    } else {
        pair(0xeceff2, 0x292e35)
    }
}
pub fn playhead() -> Hsla {
    pair(0xd43b42, 0xff737d)
}
pub fn good() -> Hsla {
    pair(0x207451, 0x65d69c)
}
