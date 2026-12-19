//! Analyzer display language. Only the GUI host selects a language. Protocol
//! fields, filter expressions, serialized identifiers and logs stay unchanged.
use std::{
    borrow::Cow,
    sync::atomic::{AtomicU8, Ordering},
};

mod errors;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Language {
    English,
    SimplifiedChinese,
}

// Projections are also prepared on worker threads. Only the choice changes,
// the bundled catalogs are immutable and have no initialization dependency.
static CURRENT: AtomicU8 = AtomicU8::new(Language::SimplifiedChinese as u8);

impl Language {
    pub fn current() -> Self {
        match CURRENT.load(Ordering::Relaxed) {
            n if n == Self::English as u8 => Self::English,
            _ => Self::SimplifiedChinese,
        }
    }

    pub fn select(self) {
        CURRENT.store(self as u8, Ordering::Relaxed);
    }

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

include!(concat!(env!("OUT_DIR"), "/messages.rs"));

/// A short notification may outlive the task that produced it. Keep the
/// rendered alternatives, never a reference to a task, session or error.
/// Static labels stay borrowed. Per-frame labels use `tr!` directly instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    english: Cow<'static, str>,
    chinese: Cow<'static, str>,
}

impl Notice {
    pub fn new<S: Into<Cow<'static, str>>>(render: impl Fn(Language) -> S) -> Self {
        Self {
            english: render(Language::English).into(),
            chinese: render(Language::SimplifiedChinese).into(),
        }
    }

    pub fn text(&self, language: Language) -> &str {
        match language {
            Language::English => &self.english,
            Language::SimplifiedChinese => &self.chinese,
        }
    }

    pub fn current(&self) -> &str {
        self.text(Language::current())
    }
}

impl From<&'static str> for Notice {
    fn from(value: &'static str) -> Self {
        Self::new(|_| value)
    }
}

/// Look up a bundled label or format a message. The arguments are borrowed
/// like `format!` arguments. Missing keys and incorrect arguments fail to build.
#[macro_export]
macro_rules! tr {
    ($key:ident $(, $arg:expr)* $(,)?) => {
        $crate::messages::Language::current().$key($(&$arg),*)
    };
}

#[cfg(test)]
mod tests {
    use super::Language::{self, English, SimplifiedChinese};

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
    fn labels_and_numeric_formatting_use_the_selected_catalog() {
        assert_eq!(English.action_overview(), "Overview");
        assert_eq!(SimplifiedChinese.action_overview(), "概览");
        assert!(
            English
                .guide_chunk_size_help(&2017_u32, &2017_u32)
                .contains("0x7E1")
        );
        assert!(
            SimplifiedChinese
                .guide_chunk_size_help(&2017_u32, &2017_u32)
                .contains("2017 B")
        );
    }
}
