//! Audit the same definitions used by the derive. This intentionally visits
//! explicit schemas in library sources, including optional feature modules.
//! It cannot see code emitted by other macros.

use std::{collections::BTreeMap, fs, path::Path};

use quote::quote;
use syn::{Attribute, Item, Meta, Token, punctuated::Punctuated};

use super::parse_schema;

#[derive(Default)]
struct Inventory {
    keys: BTreeMap<String, String>,
    gaps: (usize, usize),
    roots: usize,
    direct: usize,
    problems: Vec<String>,
}

impl Inventory {
    fn record(&mut self, key: String, item: String, doc: Option<&str>) {
        if let Some(other) = self.keys.insert(key.clone(), item.clone()) {
            self.problems
                .push(format!("{key} shared by {other} and {item}"));
        }
        if doc.is_some_and(|d| d.contains('§')) {
            self.problems
                .push(format!("{item} embeds its citation in its summary"));
        }
    }

    fn items(&mut self, path: &Path, items: &[Item]) {
        for item in items {
            let attrs = match item {
                Item::Struct(s) => &s.attrs,
                Item::Enum(e) => &e.attrs,
                Item::Mod(m) => {
                    if !test_only(&m.attrs)
                        && let Some((_, body)) = &m.content
                    {
                        self.items(path, body);
                    }
                    continue;
                }
                _ => continue,
            };
            if test_only(attrs) || !attrs.iter().any(is_schema) {
                continue;
            }
            let input = syn::parse2(quote!(#item)).unwrap();
            let schema = parse_schema(&input).unwrap();
            let root = format!("{}::{}", path.display(), input.ident);
            let key = schema.schema_key;
            self.roots += 1;
            self.record(key.clone(), root.clone(), schema.root_doc.as_deref());
            let inherits = schema.root_metadata.refs.inheritable();
            self.gaps.0 += usize::from(schema.root_metadata.refs.is_empty());
            for field in &schema.items {
                self.record(
                    format!("{key}.{}", field.key()),
                    format!("{root}.{}", field.rust_ident),
                    field.doc.as_deref(),
                );
                self.direct += usize::from(!field.metadata.refs.is_empty());
                self.gaps.1 += usize::from(!inherits && field.metadata.refs.is_empty());
            }
        }
    }

    fn directory(&mut self, dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if !path.ends_with("tests") {
                    self.directory(&path);
                }
            } else if path.extension().is_some_and(|x| x == "rs") && !path.ends_with("tests.rs") {
                let source = fs::read_to_string(&path).unwrap();
                if source.contains("WireSchema") {
                    let file = syn::parse_file(&source)
                        .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                    self.items(&path, &file.items);
                }
            }
        }
    }
}

fn test_only(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg") && a.parse_args::<syn::Ident>().is_ok_and(|x| x == "test")
    })
}

fn is_schema(attr: &Attribute) -> bool {
    attr.path().is_ident("derive")
        && attr
            .parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)
            .unwrap()
            .iter()
            .any(|m| {
                m.path()
                    .segments
                    .last()
                    .is_some_and(|s| s.ident == "WireSchema")
            })
}

// Missing schema citations and fields without either local citations or
// inherited syntax/semantics. Lower the relevant limit when filling a gap.
// A value table by itself does not establish the meaning of a field.
fn gap_limit(name: &str) -> (usize, usize) {
    match name {
        "codec/aac" => (26, 337),
        "codec/ac3" => (10, 163),
        "codec/h26x" => (5, 47),
        "codec/mp3" => (7, 73),
        "codec/opus" => (7, 114),
        "codec/vp8" => (4, 106),
        "codec/vp9" => (5, 137),
        "formats/amf" => (1, 0),
        "formats/dash" => (11, 90),
        "formats/flv" => (10, 51),
        "formats/hls" => (15, 83),
        "formats/id3" => (4, 27),
        "formats/ivf" => (3, 14),
        "formats/moq" => (12, 86),
        "formats/mp4" => (1, 2),
        "formats/rtp" => (1, 5),
        "formats/rtsp" => (4, 40),
        _ => (0, 0),
    }
}

#[test]
fn schema_ids_are_unique_and_source_gaps_do_not_grow() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut problems = Vec::new();
    for lib in ["codec", "formats"] {
        for entry in fs::read_dir(root.join(lib)).unwrap() {
            let dir = entry.unwrap().path();
            if !dir.join("src").is_dir() {
                continue;
            }
            let name = format!("{lib}/{}", dir.file_name().unwrap().to_string_lossy());
            let mut inventory = Inventory::default();
            inventory.directory(&dir.join("src"));
            let (roots, fields) = inventory.gaps;
            let (max_roots, max_fields) = gap_limit(&name);
            if roots > max_roots || fields > max_fields {
                problems.push(format!(
                    "{name}: {roots} uncited schemas (limit {max_roots}), {fields} uncited fields (limit {max_fields})"
                ));
            }
            eprintln!(
                "{name}: {} schemas ({roots} uncited), {} fields ({} direct, {fields} uncited)",
                inventory.roots,
                inventory.keys.len() - inventory.roots,
                inventory.direct
            );
            problems.extend(inventory.problems);
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
