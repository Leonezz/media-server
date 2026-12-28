//! Audit the same definitions used by the derive. This intentionally visits
//! explicit schemas in library sources, including optional feature modules.
//! It cannot enumerate macro expansions for package-wide collision checks.
//! Per-definition checks also run at derive time on actual expansions.

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use quote::quote;
use syn::{Attribute, Item, Meta, Token, punctuated::Punctuated};

use super::{ItemRole, parse_schema, references::FieldSource};

#[derive(Default)]
struct Inventory {
    keys: BTreeMap<String, String>,
    roots: usize,
    local_roots: usize,
    fields: usize,
    direct: usize,
    inherited: usize,
    local: usize,
    summaries: usize,
    stored: usize,
    transient: usize,
    opaque: usize,
    scopes: usize,
    computed: usize,
    problems: Vec<String>,
}

impl Inventory {
    fn record(&mut self, key: String, item: String) {
        if let Some(other) = self.keys.insert(key.clone(), item.clone()) {
            self.problems
                .push(format!("{key} shared by {other} and {item}"));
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
            let input: syn::DeriveInput = syn::parse2(quote!(#item)).unwrap();
            let root = format!("{}::{}", path.display(), input.ident);
            let schema = match parse_schema(&input) {
                Ok(schema) => schema,
                Err(error) => {
                    self.problems.push(format!("{root}: {error}"));
                    continue;
                }
            };
            self.problems.extend(
                schema
                    .definition_errors(&input.ident)
                    .into_iter()
                    .map(|e| format!("{}::{e}", path.display())),
            );
            let key = schema.schema_key;
            self.roots += 1;
            self.record(key.clone(), root.clone());
            if schema.root_metadata.is_local() {
                self.local_roots += 1;
            }
            for field in &schema.items {
                self.fields += 1;
                let name = format!("{root}.{}", field.rust_ident);
                self.record(format!("{key}.{}", field.key()), name);
                match field.metadata.field_source(&schema.root_metadata) {
                    Some(FieldSource::Local) => self.local += 1,
                    Some(FieldSource::Direct) => self.direct += 1,
                    Some(FieldSource::Inherited) => self.inherited += 1,
                    None => {} // Reported by definition_errors.
                }
                match field.role {
                    ItemRole::Stored => self.stored += 1,
                    ItemRole::Transient => self.transient += 1,
                    ItemRole::Opaque => self.opaque += 1,
                    ItemRole::Scope => self.scopes += 1,
                    ItemRole::Computed => self.computed += 1,
                }
                if field.doc.is_some() {
                    self.summaries += 1;
                }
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

#[test]
fn audit_distinguishes_local_metadata_from_missing_evidence() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, syntax = "3")]
        #[wire_computed(diagnostic, local, doc = "Reports the missing input.")]
        #[wire_transient(id, doc = "Selects the record type.")]
        #[wire_opaque(tail, doc = "Uninterpreted extension bytes.")]
        #[wire_transient(extra, direct_only, spec = B, doc = "Indicates an extended header.")]
        struct Header;

        #[derive(WireSchema)]
        #[wire(local, doc = "Groups decoded data by the selected version.")]
        #[wire_scope(payload, spec = A, doc = "Contains the version-specific record.")]
        struct Wrapper;

        #[derive(WireSchema)]
        #[wire(spec = A, constraint = "5")]
        #[wire_transient(code, values = Codes, doc = "Selects the payload format.")]
        struct Incomplete;
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!((audit.roots, audit.local_roots), (3, 1));
    assert_eq!((audit.direct, audit.inherited, audit.local), (2, 2, 1));
    assert_eq!(audit.opaque, 1);
    assert_eq!(audit.problems.len(), 1);
    assert!(audit.problems[0].contains("Incomplete.code requires a direct or inherited source"));
}

#[test]
fn audit_resolves_clause_documents_even_in_disabled_modules() {
    let file: syn::File = syn::parse_quote! {
        #[cfg(feature = "optional")]
        mod optional {
            #[derive(WireSchema)]
            #[wire(syntax = "5.1")]
            struct NoDocument;

            #[derive(WireSchema)]
            #[wire(reference(spec = A, clause = "5.2"))]
            #[wire_transient(code, semantics = "5.3", doc = "Identifies the record.")]
            struct NoDefaultDocument;
        }
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!(
        audit.problems,
        [
            "example.rs::NoDocument: clause requires a field or container spec",
            "example.rs::NoDefaultDocument: clause requires a field or container spec",
        ]
    );
}

#[test]
fn audit_keeps_implementation_notes_out_of_standard_definitions() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, syntax = "3", doc = "YAMS accepts either version.")]
        #[wire_computed(diagnostic, local, doc = "This parser reports missing data here.")]
        #[wire_transient(flags, doc = "This reader ignores the high bit.")]
        #[wire_transient(size, doc = "Length as defined in §3.")]
        struct Header {
            /// Identifies the header layout.
            #[wire(semantics = "3.1", note = "This parser accepts only version zero.")]
            version: u8,
            /// Receivers must ignore reserved bits.
            reserved: u8,
        }
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!(audit.problems.len(), 4);
    assert!(
        audit
            .problems
            .iter()
            .any(|p| p.contains("Header.size embeds its citation"))
    );
    for (field, part) in [
        ("wire schema Header", "summary"),
        ("wire field Header.flags", "summary"),
        ("wire field Header.version", "note"),
    ] {
        assert!(audit.problems.contains(&format!(
            "example.rs::{field} describes implementation behavior in its {part}"
        )));
    }

    let input = syn::parse2(quote!(#file)).unwrap();
    let errors = super::expand_wire_schema(&input).unwrap_err();
    assert!(
        errors
            .into_iter()
            .map(|e| format!("example.rs::{e}"))
            .eq(audit.problems)
    );
}

#[test]
fn audit_requires_a_summary_for_each_field_even_with_a_documented_parent() {
    let file: syn::File = syn::parse_quote! {
        /// Header shared by all messages.
        #[derive(WireSchema)]
        #[wire(spec = A, syntax = "3")]
        #[wire_transient(flags)]
        #[wire_scope(entry)]
        #[wire_computed(count, spec = B)]
        struct Header {
            version: u8,
            /// Size of the payload in bytes.
            length: u16,
        }

        #[derive(WireSchema)]
        #[wire(spec = A, variant_scopes)]
        enum Payload {
            Audio,
            #[wire(skip)]
            Unknown,
        }
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!((audit.fields, audit.summaries, audit.computed), (6, 1, 1));
    assert_eq!(
        audit.problems,
        [
            "example.rs::wire field Header.version requires a nonempty summary",
            "example.rs::wire field Header.flags requires a nonempty summary",
            "example.rs::wire field Header.entry requires a nonempty summary",
            "example.rs::wire field Header.count requires a nonempty summary",
            "example.rs::wire field Payload.audio requires a nonempty summary",
        ]
    );
}

#[test]
fn schema_ids_are_unique_and_fields_have_sources_and_summaries() {
    // Cargo supplies the package prefixes used in generated field keys.
    // Discover new members without a second list of workspace directories.
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["metadata", "--format-version=1", "--no-deps", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut problems = Vec::new();
    let mut fields = 0;
    let mut schemas = 0;
    for package in metadata["packages"].as_array().unwrap() {
        let name = package["name"].as_str().unwrap();
        let dir = Path::new(package["manifest_path"].as_str().unwrap())
            .parent()
            .unwrap()
            .join("src");
        if !dir.is_dir() {
            continue;
        }
        let mut inventory = Inventory::default();
        inventory.directory(&dir);
        if inventory.roots > 0 {
            eprintln!(
                "{name}: {} schemas ({} local), {} fields ({} direct, {} inherited, {} local), {} summaries ({} stored, {} transient, {} opaque, {} scopes, {} computed)",
                inventory.roots,
                inventory.local_roots,
                inventory.fields,
                inventory.direct,
                inventory.inherited,
                inventory.local,
                inventory.summaries,
                inventory.stored,
                inventory.transient,
                inventory.opaque,
                inventory.scopes,
                inventory.computed,
            );
            fields += inventory.fields;
            schemas += inventory.roots;
        }
        problems.extend(inventory.problems);
    }
    eprintln!("Explicit workspace definitions: {schemas} schemas, {fields} fields");
    assert!(schemas > 0 && fields > 0);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
