//! The desktop host owns OS locale detection and the per-user preference.
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use gpui::{App, Global};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    English,
    SimplifiedChinese,
}

impl Language {
    pub fn tag(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::SimplifiedChinese => "zh-CN",
        }
    }

    /// Resolve an ordered list of OS language preferences, ignoring unsupported
    /// languages. All Chinese variants use our Simplified Chinese catalog.
    pub fn resolve(locales: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        for locale in locales {
            let code = locale
                .as_ref()
                .trim()
                .split(['-', '_', '.', '@'])
                .next()
                .unwrap_or_default();
            if code.eq_ignore_ascii_case("zh") {
                return Self::SimplifiedChinese;
            }
            if code.eq_ignore_ascii_case("en") {
                return Self::English;
            }
        }
        Self::English
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preference {
    #[default]
    System,
    Fixed(Language),
}

impl Preference {
    fn resolve(self) -> Language {
        match self {
            Self::System => Language::resolve(sys_locale::get_locales()),
            Self::Fixed(language) => language,
        }
    }

    fn read(path: &Path) -> io::Result<Self> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::System),
            Err(e) => return Err(e),
        };
        let mut value = String::new();
        file.take(65).read_to_string(&mut value)?;
        if value.len() > 64 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match value.trim() {
            "system" => Ok(Self::System),
            "en" => Ok(Self::Fixed(Language::English)),
            "zh-CN" => Ok(Self::Fixed(Language::SimplifiedChinese)),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }

    fn save(self, path: &Path) -> io::Result<()> {
        let directory = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        let value = match self {
            Self::System => "system",
            Self::Fixed(language) => language.tag(),
        };
        writeln!(file, "{value}")?;
        file.persist(path)?;
        Ok(())
    }
}

fn preference_path() -> io::Result<PathBuf> {
    dirs::config_dir()
        .map(|dir| dir.join("cc.zhuwenq.yams-analyzer").join("language"))
        .ok_or_else(|| io::ErrorKind::NotFound.into())
}

#[derive(Clone, Copy)]
pub struct LanguageSettings {
    pub preference: Preference,
    pub temporary: bool,
}

impl Global for LanguageSettings {}

impl LanguageSettings {
    pub fn init(cx: &mut App) {
        let preference = preference_path()
            .and_then(|path| Preference::read(&path))
            .unwrap_or_else(|error| {
                tracing::warn!(operation = "language.read", kind = ?error.kind(), "using system language");
                Preference::System
            });
        Self {
            preference,
            temporary: false,
        }
        .apply(cx);
    }

    pub fn change(preference: Preference, cx: &mut App) {
        let temporary = match preference_path().and_then(|path| preference.save(&path)) {
            Ok(()) => false,
            Err(error) => {
                tracing::warn!(operation = "language.save", kind = ?error.kind(), "language change is temporary");
                true
            }
        };
        Self {
            preference,
            temporary,
        }
        .apply(cx);
        cx.refresh_windows();
    }

    fn apply(self, cx: &mut App) {
        let language = self.preference.resolve();
        gpui_kit::component::set_locale(language.tag());
        cx.set_global(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Language::{English, SimplifiedChinese};

    #[test]
    fn resolves_system_preferences_in_order() {
        for code in ["zh-Hans-CN", "ZH_cn.UTF-8", "zh", "zh-Hant-TW"] {
            assert_eq!(Language::resolve(["fr", code, "en"]), SimplifiedChinese);
        }
        assert_eq!(Language::resolve(["en-GB", "zh-CN"]), English);
        assert_eq!(Language::resolve(["ja-JP", "C", "zho"]), English);
        assert_eq!(Language::resolve(Vec::<String>::new()), English);
    }

    #[test]
    fn preference_round_trip_preserves_system_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app/language");
        assert_eq!(Preference::read(&path).unwrap(), Preference::System);
        for choice in [
            Preference::Fixed(Language::English),
            Preference::Fixed(Language::SimplifiedChinese),
            Preference::System,
        ] {
            choice.save(&path).unwrap();
            assert_eq!(Preference::read(&path).unwrap(), choice);
        }
    }

    #[test]
    fn corrupt_or_unsupported_preferences_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("language");
        for data in [b"fr".as_slice(), b"", &[0xff], &[b' '; 128]] {
            fs::write(&path, data).unwrap();
            assert_eq!(
                Preference::read(&path).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        assert!(Preference::System.save(&path.join("language")).is_err());
    }
}
