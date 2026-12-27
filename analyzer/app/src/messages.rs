//! Status messages can outlive the operation that produced them. Snapshot
//! user-facing text for each bundled locale before dropping the source error.
use std::borrow::Cow;

mod errors;
pub use errors::analyzer_error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    texts: Vec<(Cow<'static, str>, Cow<'static, str>)>,
}

impl Notice {
    pub fn new<S: Into<Cow<'static, str>>>(render: impl Fn(&str) -> S) -> Self {
        let texts = rust_i18n::available_locales!()
            .into_iter()
            .map(|locale| {
                let text = render(&locale).into();
                (locale, text)
            })
            .collect();
        Self { texts }
    }

    pub fn text(&self, language: &str) -> &str {
        let (_, text) = self
            .texts
            .iter()
            .find(|(locale, _)| locale == language)
            .unwrap_or_else(|| {
                self.texts
                    .iter()
                    .find(|(locale, _)| locale == "en")
                    .expect("bundled English messages")
            });
        text
    }

    pub fn current(&self) -> &str {
        self.text(&rust_i18n::locale())
    }
}

impl From<&'static str> for Notice {
    fn from(value: &'static str) -> Self {
        Self::new(|_| value)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rust_i18n::t;

    #[test]
    fn both_catalogs_are_complete_and_use_the_same_named_arguments() {
        let en: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../resources/en.json")).unwrap();
        let zh: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../resources/zh-CN.json")).unwrap();
        assert!(en.keys().eq(zh.keys()));
        fn parameters(text: &str) -> Vec<&str> {
            let mut names: Vec<_> = text
                .split("%{")
                .skip(1)
                .map(|tail| tail.split_once('}').unwrap().0)
                .collect();
            names.sort_unstable();
            names
        }
        for (key, english) in &en {
            let chinese = &zh[key];
            assert!(
                !english.trim().is_empty() && !chinese.trim().is_empty(),
                "{key}"
            );
            assert_eq!(parameters(english), parameters(chinese), "{key}");
            assert_eq!(t!(key.as_str(), locale = "en"), english.as_str(), "{key}");
            assert_eq!(
                t!(key.as_str(), locale = "zh-CN"),
                chinese.as_str(),
                "{key}"
            );
        }
    }

    #[test]
    fn numeric_formats_and_english_fallback() {
        assert_eq!(t!("action_overview", locale = "de"), "Overview");
        assert_eq!(t!("action_overview", locale = "zh-CN"), "概览");
        for locale in ["en", "zh-CN"] {
            let text = t!("guide_payload_length_help", locale = locale, hex = 2017_u32 : {:X}, bytes = 2017_u32);
            assert!(text.contains("0x7E1") && text.contains("2017 B"));
        }
    }
}
