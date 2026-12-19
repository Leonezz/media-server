//! Compile the two catalogs into methods on Language. The Rust compiler checks
//! call sites and formatting traits. No JSON parsing or key lookup on render.
use std::{
    collections::BTreeMap,
    env,
    fmt::{self, Write},
    fs,
    path::PathBuf,
};

use serde::de::{Deserializer, Error, MapAccess, Visitor};

type Catalog = BTreeMap<String, String>;

// Deserializing directly into a map silently overwrites duplicate translations.
struct CatalogVisitor;

impl<'de> Visitor<'de> for CatalogVisitor {
    type Value = Catalog;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a map of message keys to translations")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Catalog, A::Error> {
        let mut catalog = Catalog::new();
        while let Some(key) = map.next_key::<String>()? {
            if !key.starts_with(|c: char| c.is_ascii_lowercase())
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            {
                return Err(A::Error::custom(format!("invalid message key: {key}")));
            }
            if catalog.contains_key(&key) {
                return Err(A::Error::custom(format!("duplicate message key: {key}")));
            }
            catalog.insert(key, map.next_value()?);
        }
        Ok(catalog)
    }
}

fn read(locale: &str) -> Catalog {
    let path = format!("resources/{locale}.json");
    println!("cargo:rerun-if-changed={path}");
    let bytes = fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut json = serde_json::Deserializer::from_slice(&bytes);
    let catalog = json
        .deserialize_map(CatalogVisitor)
        .unwrap_or_else(|e| panic!("{path}: {e}"));
    json.end().unwrap_or_else(|e| panic!("{path}: {e}"));
    catalog
}

// Explicit indices allow translations to reorder arguments. Keep the formatting
// (in particular sign, precision and hex width) identical in every locale.
fn parameters<'a>(key: &str, text: &'a str) -> BTreeMap<usize, &'a str> {
    assert!(!text.trim().is_empty(), "empty translation: {key}");
    let mut params = BTreeMap::new();
    for tail in text.split('{').skip(1) {
        let (field, _) = tail
            .split_once('}')
            .unwrap_or_else(|| panic!("{key}: unclosed field"));
        let (index, spec) = field.split_once(':').unwrap_or((field, ""));
        let index = index
            .parse::<usize>()
            .unwrap_or_else(|_| panic!("{key}: expected an indexed field, found {field}"));
        if let Some(old) = params.insert(index, spec) {
            assert_eq!(
                old, spec,
                "{key}: inconsistent formatting for argument {index}"
            );
        }
    }
    assert!(
        params.keys().copied().eq(0..params.len()),
        "{key}: expected consecutive argument indices from 0"
    );
    params
}

fn main() {
    let en = read("en");
    let zh = read("zh-CN");
    for key in en.keys().chain(zh.keys()) {
        assert!(
            en.contains_key(key) && zh.contains_key(key),
            "missing translation: {key}"
        );
    }

    let mut output = String::from("impl Language {\n");
    for (key, english) in en {
        let chinese = &zh[&key];
        let args = parameters(&key, &english);
        assert_eq!(
            args,
            parameters(&key, chinese),
            "translation arguments differ: {key}"
        );
        if args.is_empty() {
            writeln!(output, "#[inline] pub fn {key}(self) -> &'static str {{
                match self {{ Self::English => {english:?}, Self::SimplifiedChinese => {chinese:?} }}
            }}").unwrap();
            continue;
        }
        let mut signature = String::new();
        let mut values = String::new();
        for (index, spec) in args {
            let kind = match spec.chars().last() {
                Some('X') => "UpperHex",
                Some('x') => "LowerHex",
                Some('b') => "Binary",
                Some('?') => "Debug",
                _ => "Display",
            };
            write!(signature, ", a{index}: &dyn std::fmt::{kind}").unwrap();
            write!(values, ", a{index}").unwrap();
        }
        writeln!(
            output,
            "#[allow(clippy::too_many_arguments)] pub fn {key}(self{signature}) -> String {{
            match self {{
                Self::English => format!({english:?}{values}),
                Self::SimplifiedChinese => format!({chinese:?}{values}),
            }}
        }}"
        )
        .unwrap();
    }
    output.push_str("}\n");
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("messages.rs"),
        output,
    )
    .unwrap();
}
