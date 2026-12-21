pub mod badge;
pub mod card;
pub mod controls;
pub mod data;
pub mod kv_row;
pub mod outline;
pub mod slots;
pub mod workspace;

pub use badge::StatusBadge;
pub use card::{MetricCard, card, card_title, guide_note, heading, readout};
pub use controls::{
    action, appearance_picker, brand, choice, control_group, divider, icon_button, keycap, primary,
    segmented, toggle, tool, toolbar_icon,
};
pub use kv_row::{KeyValueRow, PanelHeader};

/// Keep row and timing labels consistent. Use the original badge in full readouts.
pub fn compact_badge(label: &str) -> &str {
    match label {
        "AUD" => "A",
        "KEY" => "K",
        "META" => "M",
        "CFG" => "C",
        "SIG" => "S",
        other => other,
    }
}

pub fn bytes(value: usize) -> String {
    for (scale, unit) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if value >= scale {
            return format!("{:.2} {unit}", value as f64 / scale as f64);
        }
    }
    format!("{value} B")
}

pub fn duration(ms: i64) -> String {
    if ms < 0 {
        return "—".into();
    }
    let seconds = ms / 1000;
    let sub = ms % 1000;
    format!(
        "{:02}:{:02}:{:02}.{sub:03}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}
