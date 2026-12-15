pub mod badge;
pub mod card;
pub mod controls;
pub mod kv_row;
pub mod slots;

pub use badge::StatusBadge;
pub use card::{MetricCard, card, card_title, guide_note, heading, readout};
pub use controls::{AppearancePicker, segmented};
pub use kv_row::{KeyValueRow, PanelHeader};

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
