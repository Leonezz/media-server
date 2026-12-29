//! Audit the same definitions used by the derive. This intentionally visits
//! explicit schemas in library sources, including optional feature modules.
//! Additive cfg_attr declarations are reported separately. Only rustc knows
//! which declarations and macro expansions exist in an actual build.
//! Per-definition checks also run at derive time on actual expansions.

use std::{collections::BTreeMap, fs, path::Path, process::Command};

use quote::quote;
use syn::{Attribute, DeriveInput, Item, Meta, Token, punctuated::Punctuated};

use super::{
    ItemRole, SchemaItem, parse_schema,
    references::{Domain, FieldSource},
};

/// A table citation describes a source, not the existence of a lookup.
/// Keep negotiated fields visible even when they also have static assignments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Category {
    CodeWithTable,
    CodeWithoutTable,
    ContextualWithTables,
    NegotiatedWithTable,
    Negotiated,
    Numeric,
    Flag,
    Bitmask,
    Fixed,
    Reserved,
    Identifier,
    Text,
    Structure,
    Bytes,
    Contextual,
    Opaque,
    Scope,
    Local,
    TableCitationOnly,
    Unclassified,
}

impl Category {
    fn of(field: &SchemaItem) -> Self {
        let meta = &field.metadata;
        if field.role == ItemRole::Scope {
            return Self::Scope;
        }
        if meta.is_local() {
            return Self::Local;
        }
        match meta.domain() {
            Some(Domain::Code) if meta.has_table() => Self::CodeWithTable,
            Some(Domain::Code) => Self::CodeWithoutTable,
            Some(Domain::Negotiated) if meta.has_table() => Self::NegotiatedWithTable,
            Some(Domain::Negotiated) => Self::Negotiated,
            Some(Domain::Numeric) => Self::Numeric,
            Some(Domain::Flag) => Self::Flag,
            Some(Domain::Bitmask) => Self::Bitmask,
            Some(Domain::Fixed) => Self::Fixed,
            Some(Domain::Reserved) => Self::Reserved,
            Some(Domain::Identifier) => Self::Identifier,
            Some(Domain::Text) => Self::Text,
            Some(Domain::Structure) => Self::Structure,
            Some(Domain::Bytes) => Self::Bytes,
            Some(Domain::Contextual) if meta.has_table() => Self::ContextualWithTables,
            Some(Domain::Contextual) => Self::Contextual,
            Some(Domain::Opaque) => Self::Opaque,
            None if meta.refs.cites_table() => Self::TableCitationOnly,
            None => Self::Unclassified,
        }
    }
}

#[derive(Default)]
struct Inventory {
    keys: BTreeMap<String, String>,
    categories: BTreeMap<String, Category>,
    conditional: Vec<Conditional>,
    deferred: Vec<String>,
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

struct Conditional {
    key: String,
    category: Category,
    predicate: String,
    origin: String,
}

impl Inventory {
    fn record(&mut self, key: String, item: String) {
        if let Some(other) = self.keys.insert(key.clone(), item.clone()) {
            self.problems
                .push(format!("{key} shared by {other} and {item}"));
        }
    }

    // Root-level field attributes are additive. Reuse the derive parser for
    // IDs, roles, inherited sources, and domains. Never guess a host feature
    // set or merge mutually exclusive attributes into a single schema.
    fn conditional_fields(
        &mut self,
        input: &DeriveInput,
        root: &str,
        mut direct: usize,
        attr: &Attribute,
        outer: Option<&str>,
    ) {
        let Ok(args) = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
            self.deferred.push(format!("{root}: {}", quote!(#attr)));
            return;
        };
        let mut args = args.into_iter();
        let Some(condition) = args.next() else {
            return;
        };
        let predicate = match outer {
            Some(parent) => format!("all({parent}, {})", quote!(#condition)),
            None => quote!(#condition).to_string(),
        };
        let mut expanded = input.clone();
        let mut nested = Vec::<Attribute>::new();
        for meta in args {
            if [
                "wire_scope",
                "wire_transient",
                "wire_opaque",
                "wire_computed",
            ]
            .iter()
            .any(|name| meta.path().is_ident(name))
            {
                expanded.attrs.push(syn::parse_quote!(#[#meta]));
            } else if meta.path().is_ident("cfg_attr") {
                nested.push(syn::parse_quote!(#[#meta]));
            } else if meta.path().is_ident("wire") {
                self.deferred.push(format!("{root}: {}", quote!(#attr)));
            }
        }
        if expanded.attrs.len() != input.attrs.len() {
            let schema = match parse_schema(&expanded) {
                Ok(schema) => schema,
                Err(error) => {
                    self.problems
                        .push(format!("{root} cfg({predicate}): {error}"));
                    return;
                }
            };
            for field in schema.items.iter().skip(direct) {
                let origin = format!("{root}.{}", field.rust_ident);
                for problem in field.definition_problems(&schema.root_metadata) {
                    self.problems
                        .push(format!("{origin} cfg({predicate}): {problem}"));
                }
                self.conditional.push(Conditional {
                    key: format!("{}.{}", schema.schema_key, field.key()),
                    category: Category::of(field),
                    predicate: predicate.clone(),
                    origin,
                });
            }
            direct = schema.items.len();
        }
        for child in nested {
            self.conditional_fields(&expanded, root, direct, &child, Some(&predicate));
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
            for attr in input.attrs.iter().filter(|a| a.path().is_ident("cfg_attr")) {
                self.conditional_fields(&input, &root, schema.items.len(), attr, None);
            }
            let key = schema.schema_key;
            self.roots += 1;
            self.record(key.clone(), root.clone());
            if schema.root_metadata.is_local() {
                self.local_roots += 1;
            }
            for field in &schema.items {
                self.fields += 1;
                let name = format!("{root}.{}", field.rust_ident);
                let field_key = format!("{key}.{}", field.key());
                self.categories
                    .insert(field_key.clone(), Category::of(field));
                self.record(field_key, name);
                match field.metadata.field_source(&schema.root_metadata) {
                    Some(FieldSource::Local) => self.local += 1,
                    Some(FieldSource::Direct) => self.direct += 1,
                    Some(FieldSource::Inherited) => self.inherited += 1,
                    None => {} // Reported by definition_errors.
                }
                match field.role {
                    ItemRole::Stored | ItemRole::Derived => self.stored += 1,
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
fn additive_cfg_attrs_are_distinct_from_direct_fields_and_build_results() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, id = "record", version = 3)]
        #[wire_scope(payload, doc = "Payload of this record.")]
        #[cfg_attr(all(feature = "optional", not(test)),
            wire_scope(extra, id = "extension", doc = "Optional extension."),
            wire_transient(kind, values = Codes, doc = "Extension type."))]
        #[cfg_attr(feature = "alternative", wire_scope(extra, id = "extension", doc = "Alternative extension."))]
        #[cfg_attr(feature = "nested", wire_scope(outer, doc = "Enclosing group."),
            cfg_attr(unix, wire_scope(other, doc = "Platform-specific group.")))]
        #[cfg_attr(feature = "different_name", wire(name = "other_record"))]
        struct Record;
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert!(audit.problems.is_empty(), "{:?}", audit.problems);
    assert_eq!(audit.fields, 1);
    assert_eq!(audit.categories["record@3.payload"], Category::Scope);
    assert_eq!(audit.conditional.len(), 5);
    let field = &audit.conditional[0];
    assert_eq!(field.key, "record@3.extension");
    assert_eq!(field.category, Category::Scope);
    assert!(field.predicate.contains("optional"));
    assert_eq!(audit.conditional[1].key, "record@3.kind");
    assert_eq!(audit.conditional[1].category, Category::CodeWithTable);
    assert_eq!(audit.conditional[2].key, field.key);
    assert_ne!(audit.conditional[2].predicate, field.predicate);
    assert_eq!(audit.conditional[3].key, "record@3.outer");
    let nested = &audit.conditional[4];
    assert_eq!(nested.key, "record@3.other");
    assert!(nested.predicate.contains("nested") && nested.predicate.contains("unix"));
    assert_eq!(audit.deferred.len(), 1);
}

#[test]
fn domains_follow_declarations_even_when_types_and_units_match() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, id = "header", version = 2)]
        #[wire_scope(bits, doc = "Header bit fields.")]
        #[wire_transient(mode, domain = Code, doc = "Mode code.")]
        #[wire_transient(size, quantity = PayloadBytes, doc = "Payload byte count.")]
        #[wire_computed(derived, local, doc = "Local projection.")]
        #[wire_opaque(tail, doc = "Uninterpreted extension.")]
        struct Header {
            #[wire(values = Codes, doc = "Format code.")]
            kind: u8,
            #[wire(values = Profile, domain = Negotiated, doc = "Payload type.")]
            pt: u8,
            #[wire(domain = Negotiated, doc = "Header extension identifier.")]
            ext: u8,
            #[wire(table = "Table 2", doc = "Value described in a table.")]
            cited: u8,
            #[wire(reference(spec = B, role = value_table), doc = "Referenced value.")]
            other: u8,
            #[wire(unit = "ms", domain = Numeric, doc = "Duration.")]
            duration: u8,
            #[wire(unit = "ms", id = "raw", doc = "Clock-specific value.")]
            clock: u8,
        }
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    // Keep the incomplete declarations in the report as well as rejecting
    // them. A table citation is not a lookup, and a unit is not a domain.
    let input = syn::parse2(quote!(#file)).unwrap();
    let errors = super::expand_wire_schema(&input).unwrap_err();
    assert!(
        errors
            .into_iter()
            .map(|e| format!("example.rs::{e}"))
            .eq(audit.problems.iter().cloned())
    );
    assert_eq!(audit.problems.len(), 4);
    for key in ["cited", "other", "raw"] {
        assert!(
            audit
                .problems
                .iter()
                .any(|message| message.contains(&format!("Header.{key} requires a value domain")))
        );
    }
    assert!(
        audit
            .problems
            .iter()
            .any(|message| message.contains("Header.mode") && message.contains("values = T"))
    );
    assert_eq!(audit.categories.len(), 12);
    for (key, class) in [
        ("kind", Category::CodeWithTable),
        ("mode", Category::CodeWithoutTable),
        ("pt", Category::NegotiatedWithTable),
        ("ext", Category::Negotiated),
        ("size", Category::Numeric),
        ("duration", Category::Numeric),
        ("tail", Category::Opaque),
        ("bits", Category::Scope),
        ("derived", Category::Local),
        ("cited", Category::TableCitationOnly),
        ("other", Category::TableCitationOnly),
        ("raw", Category::Unclassified),
    ] {
        assert_eq!(audit.categories[&format!("header@2.{key}")], class);
    }
}

#[test]
fn missing_domains_in_disabled_modules_and_additive_attributes_are_errors() {
    let file: syn::File = syn::parse_quote! {
        #[cfg(feature = "optional")]
        mod optional {
            #[derive(WireSchema)]
            #[wire(spec = A, syntax = "2")]
            #[cfg_attr(feature = "extra", wire_transient(mode, domain = Code, table = "Table 4", doc = "Mode code."))]
            #[cfg_attr(feature = "more", cfg_attr(unix, wire_computed(total, doc = "Total size.")))]
            struct Record {
                #[cfg(feature = "count")]
                #[wire(unit = "bytes", doc = "Payload size.")]
                length: usize,
            }

            #[derive(WireSchema)]
            #[wire(local, doc = "Grouping for the two syntax versions.")]
            struct Wrapper(#[wire(name = "revision", direct_only, spec = B, doc = "Revision number.")] u8);
        }
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!(audit.problems.len(), 4, "{:?}", audit.problems);
    for (field, message) in [
        ("Record.length", "requires a value domain"),
        ("Record.mode", "values = T"),
        ("Record.total", "requires a value domain"),
        ("Wrapper.revision", "requires a value domain"),
    ] {
        assert!(
            audit
                .problems
                .iter()
                .any(|p| p.contains(field) && p.contains(message)),
            "{field}: {:?}",
            audit.problems
        );
    }
    assert!(
        audit
            .problems
            .iter()
            .any(|p| p.contains("Record.mode") && p.contains("extra"))
    );
    assert!(
        audit
            .problems
            .iter()
            .any(|p| p.contains("Record.total") && p.contains("more") && p.contains("unix"))
    );
}

#[test]
fn audit_and_derive_reject_tables_outside_code_and_negotiated_domains() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, values = Codes)]
        struct Root;

        #[derive(WireSchema)]
        #[wire(spec = A)]
        #[wire_scope(group, values = Codes, doc = "Field group.")]
        struct Group;

        #[derive(WireSchema)]
        #[wire(spec = A, variant_scopes)]
        enum Payload {
            #[wire(values = Codes, doc = "Audio data.")]
            Audio,
        }

        #[derive(WireSchema)]
        #[wire(spec = A)]
        struct Clock {
            #[wire(domain = Numeric, values = Codes, doc = "Clock ticks.")]
            ticks: u32,
        }

        #[derive(WireSchema)]
        #[wire(spec = A)]
        #[wire_transient(size, values = Codes, quantity = PayloadBytes, doc = "Payload size.")]
        struct Count;
    };
    let mut audit = Inventory::default();
    audit.items(Path::new("example.rs"), &file.items);
    assert_eq!(audit.problems.len(), file.items.len());
    assert!(audit.categories.is_empty());
    for (item, problem) in file.items.iter().zip(audit.problems) {
        let input: syn::DeriveInput = syn::parse2(quote!(#item)).unwrap();
        let error = super::expand_wire_schema(&input).unwrap_err();
        assert_eq!(problem, format!("example.rs::{}: {error}", input.ident));
    }
}

#[test]
fn audit_distinguishes_local_metadata_from_missing_evidence() {
    let file: syn::File = syn::parse_quote! {
        #[derive(WireSchema)]
        #[wire(spec = A, syntax = "3")]
        #[wire_computed(diagnostic, local, doc = "Reports the missing input.")]
        #[wire_transient(id, domain = Identifier, doc = "Identifies the record.")]
        #[wire_opaque(tail, doc = "Uninterpreted extension bytes.")]
        #[wire_transient(extra, domain = Flag, direct_only, spec = B, doc = "Indicates an extended header.")]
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
        #[wire_transient(flags, domain = Bitmask, doc = "This reader ignores the high bit.")]
        #[wire_transient(size, domain = Numeric, doc = "Length as defined in §3.")]
        struct Header {
            /// Identifies the header layout.
            #[wire(domain = Numeric, semantics = "3.1", note = "This parser accepts only version zero.")]
            version: u8,
            /// Receivers must ignore reserved bits.
            #[wire(domain = Reserved)]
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
        #[wire_transient(flags, domain = Bitmask)]
        #[wire_scope(entry)]
        #[wire_computed(count, spec = B, domain = Numeric)]
        struct Header {
            #[wire(domain = Numeric)]
            version: u8,
            /// Size of the payload in bytes.
            #[wire(domain = Numeric)]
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

fn workspace_inventory() -> BTreeMap<String, Inventory> {
    // Cargo supplies the package prefixes used in generated field keys.
    // Cargo runs each unit test in its package directory. Resolve the workspace
    // there, even if a shared target reused a binary built in another checkout.
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--format-version=1", "--no-deps", "--offline"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut workspace = BTreeMap::new();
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
        workspace.insert(name.to_owned(), inventory);
    }
    workspace
}

#[test]
#[ignore = "optional per-definition report, sorted by stable key"]
fn list_field_domains() {
    println!("# Source declarations across features, not a compiled descriptor inventory.");
    println!(
        "# Three-column rows are direct declarations. Top-level additive cfg_attr fields follow separately."
    );
    println!(
        "# Module/item/field cfg, conditional modifiers, generated code and macro expansion require a build."
    );
    for (name, inventory) in workspace_inventory() {
        assert!(
            inventory.problems.is_empty(),
            "{}",
            inventory.problems.join("\n")
        );
        for (key, category) in inventory.categories {
            println!("{name}/{key}\t{category:?}\t{}", inventory.keys[&key]);
        }
        for field in inventory.conditional {
            println!(
                "# conditional {name}/{} {:?} cfg({}) {}",
                field.key, field.category, field.predicate, field.origin
            );
        }
        for deferred in inventory.deferred {
            println!("# requires expansion {deferred}");
        }
    }
}

#[test]
fn schema_ids_are_unique_and_fields_have_sources_and_summaries() {
    let mut problems = Vec::new();
    let mut fields = 0;
    let mut schemas = 0;
    let mut conditional = 0;
    let mut totals = BTreeMap::<Category, usize>::new();
    for (name, inventory) in workspace_inventory() {
        if inventory.roots > 0 {
            let mut counts = BTreeMap::<Category, usize>::new();
            for category in inventory.categories.values() {
                *counts.entry(*category).or_default() += 1;
                *totals.entry(*category).or_default() += 1;
            }
            eprintln!(
                "{name}: {} schemas ({} local), {} fields ({} direct, {} inherited, {} local), {} summaries ({} stored, {} transient, {} opaque, {} scopes, {} computed), {counts:?}",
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
            conditional += inventory.conditional.len();
        }
        problems.extend(inventory.problems);
    }
    eprintln!(
        "Source declarations across features: {schemas} schemas, {fields} direct fields, {conditional} conditional additions (excludes macro expansion), {totals:?}"
    );
    assert!(schemas > 0 && fields > 0);
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    assert_eq!(totals.values().sum::<usize>(), fields);
}
