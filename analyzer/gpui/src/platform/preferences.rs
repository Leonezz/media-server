//! Per-user desktop choices. No media paths or session data are persisted.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use analyzer_app::AnalysisView;
use gpui::{App, Global};
use serde::{Deserialize, Serialize};

use crate::design::{Appearance, layout::Panels};

const MAX_SETTINGS_SIZE: u64 = 16 * 1024;

pub(super) fn preference_path(name: &str) -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|dir| dir.join("cc.zhuwenq.yams-analyzer").join(name))
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

pub(super) fn write_preference(path: &Path, contents: &[u8]) -> io::Result<()> {
    let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(directory)?;
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(contents)?;
    file.persist(path)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DesktopSettings {
    pub appearance: Appearance,
    pub single_keys: bool,
    pub show_shortcuts: bool,
    pub show_resources: bool,
    pub check_updates: bool,
    pub panels: [Panels; 5],
    #[serde(skip)]
    pub temporary: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            single_keys: true,
            show_shortcuts: true,
            show_resources: true,
            check_updates: true,
            panels: AnalysisView::ALL.map(Panels::for_view),
            temporary: false,
        }
    }
}

impl Global for DesktopSettings {}

impl DesktopSettings {
    fn read(path: &Path) -> io::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_SETTINGS_SIZE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_SETTINGS_SIZE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut settings: Self = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        for view in AnalysisView::ALL {
            settings.panels[view as usize].inspector &= Panels::has_inspector(view);
        }
        Ok(settings)
    }

    fn save(&self, path: &Path) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self).map_err(io::Error::other)?;
        write_preference(path, &bytes)
    }

    pub fn init(cx: &mut App) {
        let settings = preference_path("preferences.json")
            .and_then(|path| Self::read(&path))
            .unwrap_or_else(|error| {
                tracing::warn!(operation = "preferences.read", kind = ?error.kind(), "using desktop defaults");
                Self::default()
            });
        settings.appearance.apply(cx);
        cx.set_global(settings);
    }

    pub fn change(cx: &mut App, edit: impl FnOnce(&mut Self)) {
        let previous = *cx.global::<Self>();
        let mut settings = previous;
        edit(&mut settings);
        if settings == previous && !previous.temporary {
            return;
        }
        settings.temporary = match preference_path("preferences.json")
            .and_then(|path| settings.save(&path))
        {
            Ok(()) => false,
            Err(error) => {
                tracing::warn!(operation = "preferences.save", kind = ?error.kind(), "desktop changes are temporary");
                true
            }
        };
        if settings.appearance != previous.appearance {
            settings.appearance.apply(cx);
        }
        cx.set_global(settings);
        cx.refresh_windows();
    }

    pub fn set_panels(view: AnalysisView, panels: Panels, cx: &mut App) {
        Self::change(cx, |settings| settings.panels[view as usize] = panels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::design::{Accent, Scheme, TextSize};

    #[test]
    fn desktop_choices_survive_reopening_without_media_or_transient_flags() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("analyzer/preferences.json");
        let mut settings = DesktopSettings::read(&path).unwrap();
        assert_eq!(settings, DesktopSettings::default());
        settings.appearance.scheme = Scheme::Dark;
        settings.appearance.accent = Accent::Plum;
        settings.appearance.text_size = TextSize::ExtraLarge;
        settings.show_resources = false;
        settings.single_keys = false;
        settings.check_updates = false;
        settings.panels[AnalysisView::Timing as usize].records = true;
        settings.panels[AnalysisView::Video as usize].timeline = false;
        settings.temporary = true;
        settings.save(&path).unwrap();
        settings.temporary = false;
        assert_eq!(DesktopSettings::read(&path).unwrap(), settings);
        assert!(settings.panels[AnalysisView::Overview as usize].timeline);
        assert!(!fs::read_to_string(&path).unwrap().contains("temporary"));
        DesktopSettings::default().save(&path).unwrap();
        assert_eq!(
            DesktopSettings::read(&path).unwrap(),
            DesktopSettings::default()
        );
    }

    #[test]
    fn missing_options_use_defaults_and_bad_input_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        fs::write(
            &path,
            br#"{"show_shortcuts":false,"appearance":{"scheme":"light"}}"#,
        )
        .unwrap();
        let settings = DesktopSettings::read(&path).unwrap();
        assert!(!settings.show_shortcuts);
        assert!(settings.single_keys);
        assert_eq!(settings.appearance.scheme, Scheme::Light);
        fs::write(&path, br#"{"appearance":{"density":"huge"}}"#).unwrap();
        assert!(
            DesktopSettings::read(&path)
                .unwrap_err()
                .get_ref()
                .is_some_and(|e| e.is::<serde_json::Error>())
        );
        fs::write(&path, vec![b' '; MAX_SETTINGS_SIZE as usize + 1]).unwrap();
        assert_eq!(
            DesktopSettings::read(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(settings.save(&path.join("preferences.json")).is_err());
    }
}
