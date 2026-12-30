#[cfg(test)]
mod coverage;
mod references;
mod values;

use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use references::Metadata;
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, Fields, Lit, Meta, Token, parse_macro_input,
    punctuated::Punctuated,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemRole {
    Stored,
    /// A stored member with zero-bit syntax, emitted through a ComputedSpec.
    Derived,
    Transient,
    Opaque,
    Scope,
    Computed,
}

#[derive(Clone, Copy, Default)]
enum DisplayMode {
    #[default]
    Default,
    Hex,
    Binary,
    FourCc,
}

impl DisplayMode {
    fn to_tokens(self) -> TokenStream2 {
        match self {
            Self::Default => quote!(::wire_codec::DisplayHint::Default),
            Self::Hex => quote!(::wire_codec::DisplayHint::Hex),
            Self::Binary => quote!(::wire_codec::DisplayHint::Binary),
            Self::FourCc => quote!(::wire_codec::DisplayHint::FourCc),
        }
    }
}

struct SchemaItem {
    rust_ident: Ident,
    wire_name: String,
    role: ItemRole,
    display: DisplayMode,
    unit: Option<String>,
    doc: Option<String>,
    metadata: Metadata,
    id: Option<String>,
}

impl SchemaItem {
    fn key(&self) -> &str {
        self.id.as_deref().unwrap_or(&self.wire_name)
    }

    fn definition_problems(&self, owner: &Metadata) -> impl Iterator<Item = &'static str> {
        self.metadata
            .definition_problems(self.doc.as_deref(), Some((owner, self.role)))
    }

    fn role_tokens(&self) -> TokenStream2 {
        match self.role {
            ItemRole::Stored | ItemRole::Derived => quote!(::wire_codec::FieldRole::Stored),
            ItemRole::Transient => quote!(::wire_codec::FieldRole::Transient),
            ItemRole::Opaque => quote!(::wire_codec::FieldRole::Opaque),
            ItemRole::Scope => quote!(::wire_codec::FieldRole::Scope),
            ItemRole::Computed => quote!(::wire_codec::FieldRole::Computed),
        }
    }

    fn handle_type_tokens(&self) -> TokenStream2 {
        if !self.metadata.alternatives().is_empty() {
            let count = self.metadata.alternatives().len();
            return quote!(::wire_codec::ContextualField<#count>);
        }
        match self.role {
            ItemRole::Stored | ItemRole::Transient | ItemRole::Opaque => {
                quote!(::wire_codec::FieldSpec)
            }
            ItemRole::Scope => quote!(::wire_codec::ScopeSpec),
            ItemRole::Computed | ItemRole::Derived => quote!(::wire_codec::ComputedSpec),
        }
    }

    fn handle_ctor_tokens(&self, desc_expr: TokenStream2) -> TokenStream2 {
        let alternatives = self.metadata.alternatives();
        if !alternatives.is_empty() {
            let count = alternatives.len();
            return quote!({
                static VARIANTS: &[::wire_codec::FieldSpec; #count] = &[#(
                    {
                        static SEMANTICS: ::wire_codec::Semantics = ::wire_codec::Semantics {
                            domain: ::core::option::Option::Some(::wire_codec::ValueDomain::Code),
                            values: ::core::option::Option::Some(<#alternatives as ::wire_codec::InspectValues>::TABLE),
                            ..*(#desc_expr).semantics
                        };
                        static FIELD: ::wire_codec::FieldDescriptor = ::wire_codec::FieldDescriptor {
                            semantics: &SEMANTICS,
                            ..*(#desc_expr)
                        };
                        ::wire_codec::FieldSpec::from_static(&FIELD)
                    }
                ),*];
                ::wire_codec::ContextualField::from_static(#desc_expr, VARIANTS)
            });
        }
        match self.role {
            ItemRole::Stored | ItemRole::Transient | ItemRole::Opaque => {
                quote!(::wire_codec::FieldSpec::from_static(#desc_expr))
            }
            ItemRole::Scope => quote!(::wire_codec::ScopeSpec::from_static(#desc_expr)),
            ItemRole::Computed | ItemRole::Derived => {
                quote!(::wire_codec::ComputedSpec::from_static(#desc_expr))
            }
        }
    }

    fn descriptor_tokens(
        &self,
        schema_key: &str,
        spec: Option<&syn::Path>,
    ) -> syn::Result<TokenStream2> {
        let name = &self.wire_name;
        let key = self.key();
        let rust_name = self.rust_ident.to_string();
        let role = self.role_tokens();
        let display = self.display.to_tokens();
        let unit = references::option(self.unit.as_ref());
        let semantics = self.metadata.tokens(self.doc.as_deref(), spec)?;
        Ok(quote! {
            ::wire_codec::FieldDescriptor {
                name: #name,
                rust_name: #rust_name,
                role: #role,
                display: #display,
                unit: #unit,
                key: concat!(env!("CARGO_PKG_NAME"), "/", #schema_key, ".", #key),
                semantics: #semantics,
                owner: ::core::option::Option::Some(&__ROOT_DESC),
            }
        })
    }
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains(['@', '/'])
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum FieldAccess {
    #[default]
    Direct,
    Derived,
    Skip,
}

impl FieldAccess {
    fn member_role(self) -> Option<ItemRole> {
        match self {
            Self::Direct => Some(ItemRole::Stored),
            Self::Derived => Some(ItemRole::Derived),
            Self::Skip => None,
        }
    }
}

#[derive(Default)]
struct FieldModifiers {
    rename: Option<String>,
    display: DisplayMode,
    unit: Option<String>,
    doc: Option<String>,
    metadata: Metadata,
    id: Option<String>,
    access: FieldAccess,
}

fn apply_modifier_meta(mods: &mut FieldModifiers, meta: &Meta) -> syn::Result<()> {
    if mods.metadata.parse(meta)? {
        return Ok(());
    }
    match meta {
        Meta::Path(path) => {
            if path.is_ident("hex") {
                mods.display = DisplayMode::Hex;
            } else if path.is_ident("binary") || path.is_ident("bin") {
                mods.display = DisplayMode::Binary;
            } else if path.is_ident("fourcc") {
                mods.display = DisplayMode::FourCc;
            } else if path.is_ident("skip") || path.is_ident("derived") {
                if mods.access != FieldAccess::Direct {
                    return Err(Error::new_spanned(
                        path,
                        "choose only one of `derived` or `skip`",
                    ));
                }
                mods.access = if path.is_ident("derived") {
                    FieldAccess::Derived
                } else {
                    FieldAccess::Skip
                };
            } else {
                return Err(Error::new_spanned(
                    path,
                    "unknown wire modifier (expected `hex`, `binary`, `fourcc`, `derived`, `skip`, `rename = ...`, `unit = ...`, or `doc = ...`)",
                ));
            }
        }
        Meta::NameValue(nv) => {
            let val = extract_str_lit(&nv.value)?;
            if nv.path.is_ident("id") {
                if !valid_id(&val) || mods.id.replace(val).is_some() {
                    return Err(Error::new_spanned(meta, "invalid or duplicate field id"));
                }
            } else if nv.path.is_ident("rename") || nv.path.is_ident("name") {
                mods.rename = Some(val);
            } else if nv.path.is_ident("unit") {
                mods.unit = Some(val);
            } else if nv.path.is_ident("doc") {
                mods.doc = Some(val);
            } else {
                return Err(Error::new_spanned(
                    &nv.path,
                    "unknown wire key-value option",
                ));
            }
        }
        Meta::List(list) => {
            return Err(Error::new_spanned(
                list,
                "unexpected nested list in wire field modifier",
            ));
        }
    }
    Ok(())
}

// Rust wraps fragments forwarded by macro_rules! in invisible groups.
// Preserve the same literal/path grammar and diagnostics after forwarding.
fn ungroup(mut expr: &Expr) -> &Expr {
    while let Expr::Group(group) = expr {
        expr = &group.expr;
    }
    expr
}

fn extract_str_lit(expr: &Expr) -> syn::Result<String> {
    if let Expr::Lit(el) = ungroup(expr)
        && let Lit::Str(ls) = &el.lit
    {
        return Ok(ls.value());
    }
    Err(Error::new_spanned(expr, "expected string literal"))
}

fn extract_first_doc_line(attrs: &[Attribute]) -> Option<String> {
    for attr in attrs {
        if attr.path().is_ident("doc")
            && let Meta::NameValue(nv) = &attr.meta
            && let Ok(raw) = extract_str_lit(&nv.value)
        {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn field_modifiers(attrs: &[Attribute]) -> syn::Result<FieldModifiers> {
    let mut mods = FieldModifiers {
        doc: extract_first_doc_line(attrs),
        ..Default::default()
    };
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("wire")) {
        let metas = attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
        for meta in metas {
            apply_modifier_meta(&mut mods, &meta)?;
        }
    }
    Ok(mods)
}

fn variant_scope(variant: &syn::Variant) -> syn::Result<Option<SchemaItem>> {
    let mods = field_modifiers(&variant.attrs)?;
    if mods.access == FieldAccess::Skip {
        return Ok(None);
    }
    if mods.access == FieldAccess::Derived {
        return Err(Error::new_spanned(
            variant,
            "`derived` requires a stored member",
        ));
    }
    if mods.unit.is_some() || !matches!(mods.display, DisplayMode::Default) {
        return Err(Error::new_spanned(
            variant,
            "variant scopes accept only rename, doc and skip",
        ));
    }
    let ident = &variant.ident;
    let raw = ident.to_string();
    let name = to_snake_case(raw.strip_prefix("r#").unwrap_or(&raw));
    let rust_ident = syn::parse_str(&name)
        .or_else(|_| syn::parse_str(&format!("r#{name}")))
        .map_err(|_| Error::new_spanned(ident, "cannot derive a field handle for this variant"))?;
    Ok(Some(SchemaItem {
        rust_ident,
        wire_name: mods.rename.unwrap_or(name),
        role: ItemRole::Scope,
        display: DisplayMode::Default,
        unit: None,
        doc: mods.doc,
        metadata: mods.metadata,
        id: mods.id,
    }))
}

fn parse_extra_attr(attr: &Attribute, role: ItemRole) -> syn::Result<SchemaItem> {
    let metas: Punctuated<Meta, Token![,]> =
        attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    let mut iter = metas.iter();
    let Some(first) = iter.next() else {
        return Err(Error::new_spanned(
            attr,
            "expected field identifier as first argument",
        ));
    };
    let Meta::Path(first_path) = first else {
        return Err(Error::new_spanned(
            first,
            "first argument must be a bare identifier (e.g. `#[wire_transient(forbidden_zero_bit, ...)]`)",
        ));
    };
    let Some(ident) = first_path.get_ident() else {
        return Err(Error::new_spanned(
            first_path,
            "expected single identifier, not path",
        ));
    };

    let mut mods = FieldModifiers::default();
    for meta in iter {
        apply_modifier_meta(&mut mods, meta)?;
    }
    if mods.access != FieldAccess::Direct {
        return Err(Error::new_spanned(
            attr,
            "`derived` is only valid on stored members and `skip` on members or variants",
        ));
    }
    let wire_name = mods.rename.unwrap_or_else(|| ident.to_string());
    Ok(SchemaItem {
        rust_ident: ident.clone(),
        wire_name,
        role,
        display: mods.display,
        unit: mods.unit,
        doc: mods.doc,
        metadata: mods.metadata,
        id: mods.id,
    })
}

fn split_words(s: &str) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut words = Vec::new();
    let mut cur = String::new();

    for i in 0..chars.len() {
        let c = chars[i];
        if c == '_' || c == '-' {
            if !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if i > 0 && c.is_uppercase() {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_lowercase());
            let boundary =
                prev.is_lowercase() || prev.is_ascii_digit() || (prev.is_uppercase() && next_lower);
            if boundary && !cur.is_empty() {
                words.push(std::mem::take(&mut cur));
            }
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn to_snake_case(s: &str) -> String {
    split_words(s)
        .into_iter()
        .map(|w| w.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("_")
}

fn to_screaming_snake_case(s: &str) -> String {
    split_words(s)
        .into_iter()
        .map(|w| w.to_ascii_uppercase())
        .collect::<Vec<_>>()
        .join("_")
}

/// Derive compile-time `Self::F` typed field handles and `Self::SCHEMA` static metadata.
///
/// Supported targets: named structs, tuple structs (fields annotated with `#[wire(name = "...")]`),
/// unit structs, and enums (with container attributes).
///
/// Supported attributes:
/// - Container:
///   - `#[wire(name = "custom_root_name", id = "stable_schema_id", version = 1)]`
///     IDs default to the wire name. Disambiguate roots sharing a path in one crate
///     and fields sharing a display name in one definition with explicit `id` values.
///   - `#[wire(spec = path::SPEC, syntax = "5.1", semantics = "5.2")]`
///   - Fields and roots may declare `clause`, `constraint` or `note`.
///     Roots and structural scopes have no value domain. Every other field with
///     a standard source must declare a domain or a binding that supplies one.
///     `values = T`, `quantity = Q` and `wire_opaque` imply Code, Numeric and Opaque.
///     `contextual_values = T` generates a contextual handle. Select the table with
///     `.when(condition)`, optionally declaring `fallback_values = U` for false.
///     For more alternatives, use `contextual_values(T, U, V)` and destructure `.variants()`.
///     Code requires `values = T`. A citation such as `table = "Table 2"` does
///     not supply a lookup. Use `domain = Negotiated` for a session binding,
///     with or without a static table, or `domain = Numeric` for a scalar.
///     Use `reference(spec = path::OTHER, clause = "4", role = semantics)`
///     for another document. A bare spec cites the complete document.
///   - Every field requires a nonblank first doc line or `doc = "..."` and
///     a source. Only syntax and semantics are inherited from the schema.
///     Keep citations in reference attributes and implementation details
///     out of standard summaries and notes.
///   - Use `local` with a summary for a project-defined grouping or diagnostic.
///     Local definitions have no external references. A field with `direct_only`
///     declares its own references and omits unrelated container clauses.
///   - `#[wire(variant_scopes)]` derives a snake_case scope for each enum variant.
///     Variant attributes can rename the wire path, document it or skip an opaque
///     fallback. Discriminants and shared framing stay explicit on the enum.
///   - `#[wire_scope(ident, rename = "...", doc = "...")]`
///   - `#[wire_transient(ident, rename = "...", hex, binary, fourcc, unit = "...", doc = "...")]`
///   - `#[wire_opaque(ident, rename = "...", doc = "...")]`
///   - `#[wire_computed(ident, rename = "...", unit = "...", doc = "...")]`
/// - Struct fields (named & tuple):
///   - `#[wire(derived)]` keeps the stored member's descriptor and gives it
///     a `ComputedSpec`. Emit its value with `computed` after all inputs succeed.
///     It cannot be passed to a physical read.
///   - `#[wire(rename = "...", name = "...", hex, binary, fourcc, unit = "...", doc = "...", skip)]`
#[proc_macro_derive(
    WireSchema,
    attributes(wire, wire_scope, wire_transient, wire_opaque, wire_computed)
)]
pub fn derive_wire_schema(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_wire_schema(&input) {
        Ok(ts) => ts.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

struct ParsedSchema {
    schema_key: String,
    root_wire_name: String,
    root_doc: Option<String>,
    root_metadata: Metadata,
    items: Vec<SchemaItem>,
}

impl ParsedSchema {
    fn definition_errors(&self, ident: &Ident) -> Vec<Error> {
        let mut errors = Vec::new();
        for problem in self
            .root_metadata
            .definition_problems(self.root_doc.as_deref(), None)
        {
            errors.push(Error::new_spanned(
                ident,
                format!("wire schema {ident} {problem}"),
            ));
        }
        for item in &self.items {
            for problem in item.definition_problems(&self.root_metadata) {
                errors.push(Error::new_spanned(
                    &item.rust_ident,
                    format!("wire field {ident}.{} {problem}", item.key()),
                ));
            }
        }
        errors
    }
}

fn parse_schema(input: &DeriveInput) -> syn::Result<ParsedSchema> {
    let struct_ident = &input.ident;
    let mut root_wire_name = to_snake_case(&struct_ident.to_string());
    let mut root_doc = extract_first_doc_line(&input.attrs);
    let mut root_metadata = Metadata::default();
    let mut id = None;
    let mut version = None;

    let mut extra_items = Vec::new();
    let mut variant_scopes = false;

    for attr in &input.attrs {
        if attr.path().is_ident("wire") {
            let metas: Punctuated<Meta, Token![,]> =
                attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
            for meta in &metas {
                if root_metadata.parse(meta)? {
                    continue;
                }
                if let Meta::NameValue(nv) = meta
                    && nv.path.is_ident("id")
                {
                    let value = extract_str_lit(&nv.value)?;
                    if !valid_id(&value) || id.replace(value).is_some() {
                        return Err(Error::new_spanned(meta, "invalid or duplicate schema id"));
                    }
                } else if let Meta::NameValue(nv) = meta
                    && nv.path.is_ident("version")
                {
                    let Expr::Lit(expr) = ungroup(&nv.value) else {
                        return Err(Error::new_spanned(
                            meta,
                            "expected a positive integer version",
                        ));
                    };
                    let Lit::Int(n) = &expr.lit else {
                        return Err(Error::new_spanned(
                            meta,
                            "expected a positive integer version",
                        ));
                    };
                    let value = n.base10_parse::<u16>()?;
                    if value == 0 || version.replace(value).is_some() {
                        return Err(Error::new_spanned(
                            meta,
                            "invalid or duplicate schema version",
                        ));
                    }
                } else if let Meta::NameValue(nv) = meta
                    && nv.path.is_ident("doc")
                {
                    root_doc = Some(extract_str_lit(&nv.value)?);
                } else if let Meta::NameValue(nv) = meta
                    && (nv.path.is_ident("name") || nv.path.is_ident("rename"))
                {
                    root_wire_name = extract_str_lit(&nv.value)?;
                } else if matches!(meta, Meta::Path(path) if path.is_ident("variant_scopes")) {
                    if !matches!(input.data, Data::Enum(_)) {
                        return Err(Error::new_spanned(meta, "variant_scopes requires an enum"));
                    }
                    variant_scopes = true;
                } else {
                    return Err(Error::new_spanned(
                        meta,
                        "expected a schema name or `variant_scopes`",
                    ));
                }
            }
        } else if attr.path().is_ident("wire_scope") {
            extra_items.push(parse_extra_attr(attr, ItemRole::Scope)?);
        } else if attr.path().is_ident("wire_transient") {
            extra_items.push(parse_extra_attr(attr, ItemRole::Transient)?);
        } else if attr.path().is_ident("wire_opaque") {
            extra_items.push(parse_extra_attr(attr, ItemRole::Opaque)?);
        } else if attr.path().is_ident("wire_computed") {
            extra_items.push(parse_extra_attr(attr, ItemRole::Computed)?);
        }
    }

    let mut items = Vec::new();

    match &input.data {
        Data::Struct(ds) => match &ds.fields {
            Fields::Named(named) => {
                for field in &named.named {
                    let ident = field.ident.clone().unwrap();
                    let mods = field_modifiers(&field.attrs)?;
                    let Some(role) = mods.access.member_role() else {
                        continue;
                    };
                    let wire_name = mods.rename.unwrap_or_else(|| ident.to_string());
                    items.push(SchemaItem {
                        rust_ident: ident,
                        wire_name,
                        role,
                        display: mods.display,
                        unit: mods.unit,
                        doc: mods.doc,
                        metadata: mods.metadata,
                        id: mods.id,
                    });
                }
            }
            Fields::Unit => {}
            Fields::Unnamed(unnamed) => {
                for field in &unnamed.unnamed {
                    let has_wire = field.attrs.iter().any(|attr| attr.path().is_ident("wire"));
                    if !has_wire {
                        continue;
                    }
                    let mods = field_modifiers(&field.attrs)?;
                    let Some(role) = mods.access.member_role() else {
                        continue;
                    };
                    let Some(name) = mods.rename else {
                        return Err(Error::new_spanned(
                            field,
                            "tuple struct fields with `#[wire(...)]` must specify `name = \"...\"` (or `skip`)",
                        ));
                    };
                    let rust_ident = syn::parse_str::<Ident>(&name).map_err(|err| {
                        Error::new_spanned(
                            field,
                            format!("tuple struct `#[wire(name = \"{name}\")]` must be a valid Rust identifier: {err}"),
                        )
                    })?;
                    items.push(SchemaItem {
                        rust_ident,
                        wire_name: name,
                        role,
                        display: mods.display,
                        unit: mods.unit,
                        doc: mods.doc,
                        metadata: mods.metadata,
                        id: mods.id,
                    });
                }
            }
        },
        Data::Enum(data) if variant_scopes => {
            for variant in &data.variants {
                if let Some(scope) = variant_scope(variant)? {
                    items.push(scope);
                }
            }
        }
        Data::Enum(_) => {}
        Data::Union(_) => {
            return Err(Error::new_spanned(
                struct_ident,
                "`WireSchema` cannot be derived on unions",
            ));
        }
    }

    items.extend(extra_items);
    root_metadata.validate(root_doc.as_deref(), None)?;
    root_metadata.resolve_domain(ItemRole::Scope, struct_ident)?;
    let mut keys = std::collections::HashSet::new();
    for item in &mut items {
        item.metadata
            .validate(item.doc.as_deref(), Some(&root_metadata))?;
        item.metadata.resolve_domain(item.role, &item.rust_ident)?;
        if !valid_id(item.key()) {
            return Err(Error::new_spanned(
                &item.rust_ident,
                "wire name cannot be used as a definition ID, give this field an explicit id",
            ));
        }
        if !keys.insert(item.key()) {
            return Err(Error::new_spanned(
                &item.rust_ident,
                "duplicate wire definition ID, give each field a distinct id",
            ));
        }
    }
    let id = id.as_ref().unwrap_or(&root_wire_name);
    if !valid_id(id) {
        return Err(Error::new_spanned(
            struct_ident,
            "wire name cannot be used as a definition ID, give this schema an explicit id",
        ));
    }
    let schema_key = format!("{id}@{}", version.unwrap_or(1));
    Ok(ParsedSchema {
        schema_key,
        root_wire_name,
        root_doc,
        root_metadata,
        items,
    })
}

fn expand_wire_schema(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let schema = parse_schema(input)?;
    let mut errors = schema.definition_errors(&input.ident).into_iter();
    if let Some(mut error) = errors.next() {
        error.extend(errors);
        return Err(error);
    }
    let ParsedSchema {
        schema_key,
        root_wire_name,
        root_doc,
        root_metadata,
        items,
    } = schema;
    let struct_ident = &input.ident;
    let vis = &input.vis;
    let companion_ident = format_ident!("__{}WireFields", struct_ident);
    let root_rust_name = struct_ident.to_string();
    let root_semantics = root_metadata.tokens(root_doc.as_deref(), None)?;

    let field_decls = items.iter().map(|item| {
        let id = &item.rust_ident;
        let ty = item.handle_type_tokens();
        quote!(pub #id: #ty)
    });

    let static_desc_idents: Vec<Ident> = items
        .iter()
        .map(|item| {
            let raw_name = item.rust_ident.to_string();
            let clean_name = raw_name.strip_prefix("r#").unwrap_or(&raw_name);
            Ident::new(
                &format!("__DESC_{}", clean_name.to_ascii_uppercase()),
                Span::call_site(),
            )
        })
        .collect();

    let static_desc_defs = items
        .iter()
        .zip(&static_desc_idents)
        .map(|(item, s_id)| {
            let desc = item.descriptor_tokens(&schema_key, root_metadata.refs.spec.as_ref())?;
            Ok(quote!(static #s_id: ::wire_codec::FieldDescriptor = #desc;))
        })
        .collect::<syn::Result<Vec<_>>>()?;

    let field_inits = items.iter().zip(&static_desc_idents).map(|(item, s_id)| {
        let id = &item.rust_ident;
        let ctor = item.handle_ctor_tokens(quote!(&#s_id));
        quote!(#id: #ctor)
    });

    let schema_item_refs = static_desc_idents.iter().map(|s_id| quote!(&#s_id));
    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();

    Ok(quote! {
        #[doc(hidden)]
        #[allow(non_snake_case, dead_code)]
        #[derive(Debug, Clone, Copy)]
        #vis struct #companion_ident {
            #(#field_decls,)*
        }

        const _: () = {
            static __ROOT_DESC: ::wire_codec::FieldDescriptor = ::wire_codec::FieldDescriptor {
                name: #root_wire_name,
                rust_name: #root_rust_name,
                role: ::wire_codec::FieldRole::Scope,
                display: ::wire_codec::DisplayHint::Default,
                unit: ::core::option::Option::None,
                key: concat!(env!("CARGO_PKG_NAME"), "/", #schema_key),
                semantics: #root_semantics,
                owner: ::core::option::Option::None,
            };
            #(#static_desc_defs)*
            static __ITEMS: &[&::wire_codec::FieldDescriptor] = &[
                #(#schema_item_refs,)*
            ];

            impl #impl_generics #struct_ident #ty_generics #where_clause {
                /// Strongly-typed compile-time wire field, scope, and computed property handles.
                #vis const F: #companion_ident = #companion_ident {
                    #(#field_inits,)*
                };

                /// Static structural schema for syntax trees and filter expression auto-completion.
                #vis const SCHEMA: ::wire_codec::StructSchema = ::wire_codec::StructSchema {
                    root: ::wire_codec::ScopeSpec::from_static(&__ROOT_DESC),
                    items: __ITEMS,
                };
            }
        };
    })
}

#[derive(Clone, Copy)]
enum RenameRule {
    Verbatim,
    ScreamingSnake,
    Snake,
    Lower,
    Upper,
}

impl RenameRule {
    fn from_str(s: &str, span: Span) -> syn::Result<Self> {
        match s {
            "SCREAMING_SNAKE_CASE" => Ok(Self::ScreamingSnake),
            "snake_case" => Ok(Self::Snake),
            "lowercase" => Ok(Self::Lower),
            "UPPERCASE" => Ok(Self::Upper),
            "PascalCase" | "verbatim" => Ok(Self::Verbatim),
            other => Err(Error::new(
                span,
                format!("unsupported rename_all rule `{other}`"),
            )),
        }
    }

    fn apply(self, ident: &str) -> String {
        match self {
            Self::Verbatim => ident.to_owned(),
            Self::ScreamingSnake => to_screaming_snake_case(ident),
            Self::Snake => to_snake_case(ident),
            Self::Lower => ident.to_ascii_lowercase(),
            Self::Upper => ident.to_ascii_uppercase(),
        }
    }
}

/// Derive [`wire_codec::InspectLabel`] directly on `enum` definitions.
///
/// Supported attributes:
/// - Container: `#[inspect(rename_all = "SCREAMING_SNAKE_CASE" | "snake_case" | ...)]`
/// - Variant: `#[inspect(label = "CUSTOM_LABEL")]` or `#[inspect(none)]`
/// - Opt in to an indexed table with `#[inspect(table = "codec.kind", spec = SPEC,
///   clause = "Table 1")]`. Give variants numeric or literal text `value` keys,
///   inclusive `range` keys or explicit numeric Rust discriminants. Rust variant
///   order is never used to infer a wire code.
/// - For text codes whose grammar ignores ASCII case, use
///   `#[inspect(table = "example.transport", ascii_case_insensitive)]`.
///   Each code still has one registered spelling.
#[proc_macro_derive(InspectLabel, attributes(inspect))]
pub fn derive_inspect_label(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match values::expand_inspect_label(&input) {
        Ok(ts) => ts.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[cfg(test)]
mod tests {
    use syn::parse_quote;

    use super::*;

    #[test]
    fn forwarded_macro_fragments_preserve_definition_checks() {
        use proc_macro2::{Delimiter, Group};

        let forwarded = |tokens| Group::new(Delimiter::None, tokens);
        let spec = forwarded(quote!(documents::SPEC));
        let version = forwarded(quote!(2));
        let clause = forwarded(quote!("5.2"));
        let doc = forwarded(quote!("Identifies the record."));
        let summary = forwarded(quote!(#doc));
        let input = parse_quote! {
            #[wire(spec = #spec, version = #version)]
            #[wire_transient(code, domain = Identifier, semantics = #clause, doc = #summary)]
            struct Record;
        };
        let schema = parse_schema(&input).unwrap();
        assert_eq!(schema.schema_key, "record@2");
        assert_eq!(
            schema.items[0].doc.as_deref(),
            Some("Identifies the record.")
        );
        expand_wire_schema(&input).unwrap();

        for (bad, expected) in [
            (
                forwarded(quote!("This parser stores the code.")),
                "implementation behavior",
            ),
            (forwarded(quote!(" ")), "requires a nonempty summary"),
            (forwarded(quote!(make_summary())), "expected string literal"),
        ] {
            let input = parse_quote! {
                #[wire(spec = #spec)]
                #[wire_transient(code, domain = Identifier, doc = #bad)]
                struct Record;
            };
            let error = expand_wire_schema(&input).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }

        let code = forwarded(quote!(1));
        let range = forwarded(quote!(2..=5));
        let status = forwarded(quote!(reserved));
        let table = parse_quote! {
            #[inspect(table = "events", spec = #spec, clause = #clause)]
            enum Event {
                #[inspect(value = #code)] Start,
                #[inspect(range = #range, status = #status)] Reserved(u8),
            }
        };
        values::expand_inspect_label(&table).unwrap();

        let text = forwarded(quote!("end"));
        let table = parse_quote! {
            #[inspect(table = "tokens", spec = #spec)]
            enum Token {
                #[inspect(value = #text)] End,
            }
        };
        values::expand_inspect_label(&table).unwrap();
    }

    #[test]
    fn citations_must_name_a_document_and_a_supported_role() {
        for (input, message) in [
            (
                parse_quote!(
                    #[wire(local, doc = "Example grouping.")]
                    #[wire_transient(x, syntax = "1", doc = "Position in the record.")]
                    struct S;
                ),
                "requires a field or container spec",
            ),
            (
                parse_quote!(
                    #[wire(spec = A, clause = "5..1")]
                    struct S;
                ),
                "expected a section number",
            ),
            (
                parse_quote!(
                    #[wire(reference(role = syntax))]
                    struct S;
                ),
                "reference requires spec",
            ),
            (
                parse_quote!(
                    #[wire(reference(spec = A, role = draft))]
                    struct S;
                ),
                "unknown reference role",
            ),
            (
                parse_quote!(
                    #[wire(spec = A, spec = B)]
                    struct S;
                ),
                "duplicate metadata option",
            ),
        ] {
            let err = expand_wire_schema(&input).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
        }
    }

    #[test]
    fn derived_fields_require_summaries_and_resolvable_sources() {
        for (input, message) in [
            (
                parse_quote!(
                    struct Unbound;
                ),
                "schema Unbound requires a source",
            ),
            (
                parse_quote!(
                    #[wire(spec = A)]
                    struct Header {
                        count: u8,
                    }
                ),
                "Header.count requires a nonempty summary",
            ),
            (
                parse_quote!(
                    #[wire(spec = A)]
                    #[wire_transient(flag, doc = "  ")]
                    struct Header;
                ),
                "Header.flag requires a nonempty summary",
            ),
            (
                parse_quote!(
                    #[wire(spec = A, constraint = "3")]
                    #[wire_scope(payload, doc = "Payload fields.")]
                    struct Header;
                ),
                "Header.payload requires a direct or inherited source",
            ),
            (
                parse_quote!(
                    #[wire(local, doc = "Example.")]
                    #[wire_computed(code, values = T, doc = "Code value.")]
                    struct Header;
                ),
                "Header.code requires a direct or inherited source",
            ),
            (
                parse_quote!(
                    #[wire(spec = A, variant_scopes)]
                    enum Payload {
                        Audio,
                    }
                ),
                "Payload.audio requires a nonempty summary",
            ),
        ] {
            let err = expand_wire_schema(&input).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
        }
        let valid = parse_quote! {
            #[wire(spec = A, semantics = "3")]
            #[wire_transient(flag, domain = Flag, doc = "Presence of a length prefix.")]
            #[wire_computed(size, local, doc = "Measured record length.")]
            struct Packet { #[wire(skip)] cache: usize }
        };
        expand_wire_schema(&valid).unwrap();
    }

    #[test]
    fn section_and_schema_locators_remain_structured() {
        for (label, valid) in [
            ("Annex 4.A", true),
            ("Table 4.A.1", true),
            ("Table F.4.1", true),
            ("Figure A-1", true),
            ("Appendix B.2", true),
            ("Annex 4.1", false),
            ("Table 4.A..1", false),
            ("Table A-", false),
            ("Table 5---3", false),
            ("Annex a", false),
            ("XSD MPDtype", true),
            ("XSD SegmentTimelineType/S", true),
            ("XSD MultipleSegmentBaseType/@startNumber", true),
            ("XSD ", false),
            ("XSD /@id", false),
            ("XSD Type/@", false),
            ("XSD Type/S/extra", false),
            ("XSD 2Type", false),
            ("XSD Type comment", false),
        ] {
            let schema = parse_quote! {
                #[wire(spec = A, clause = #label)]
                struct S;
            };
            assert_eq!(expand_wire_schema(&schema).is_ok(), valid, "{label}");
        }
    }

    #[test]
    fn citation_policy_requires_explicit_evidence_or_a_local_explanation() {
        for input in [
            parse_quote!(
                #[wire(local)]
                struct S;
            ),
            parse_quote!(
                #[wire_computed(x, local, doc = " ")]
                struct S;
            ),
            parse_quote!(
                #[wire(local, spec = A, doc = "Wrapper")]
                struct S;
            ),
            parse_quote!(
                #[wire_scope(x, local, values = V, doc = "Group")]
                struct S;
            ),
            parse_quote!(
                #[wire(direct_only, spec = A)]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, direct_only)]
                struct S;
            ),
            parse_quote!(
                #[wire_scope(x, direct_only, local, doc = "Group")]
                struct S;
            ),
        ] {
            assert!(expand_wire_schema(&input).is_err());
        }
    }

    #[test]
    fn value_domains_reject_contradictory_or_unknown_declarations() {
        for input in [
            parse_quote!(
                #[wire(spec = A, domain = Code)]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, fallback_values = T, doc = "Missing primary table.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, contextual_values = T, values = U, doc = "Two bindings.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, contextual_values(), doc = "Empty list.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, contextual_values(T, U), fallback_values = W, doc = "Ambiguous fallback.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_computed(x, contextual_values = V, doc = "Computed tag.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, contextual_values = V, domain = Flag, doc = "Wrong domain.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A, quantity = PayloadBytes)]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_scope(x, domain = Numeric, doc = "Group.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_scope(x, quantity = PayloadBytes, doc = "Group.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_computed(x, quantity = PayloadBytes, values = V, doc = "Derived size.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_opaque(x, domain = Code, doc = "Payload.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_opaque(x, values = V, doc = "Payload.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, domain = Opaque, quantity = PayloadBytes, doc = "Payload.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, domain = Unrecognized, doc = "Field.")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_transient(x, domain = Code, domain = Numeric, doc = "Field.")]
                struct S;
            ),
        ] {
            assert!(parse_schema(&input).is_err());
        }
    }

    #[test]
    fn derived_is_exclusive_to_stored_members() {
        for input in [
            parse_quote!(
                struct S {
                    #[wire(derived, skip)]
                    value: u8,
                }
            ),
            parse_quote!(
                struct S {
                    #[wire(skip, derived)]
                    value: u8,
                }
            ),
            parse_quote!(
                struct S {
                    #[wire(derived, derived)]
                    value: u8,
                }
            ),
            parse_quote!(
                #[wire_transient(code, derived)]
                struct S;
            ),
            parse_quote!(
                #[wire_computed(code, derived)]
                struct S;
            ),
            parse_quote!(
                #[wire(variant_scopes)]
                enum E {
                    #[wire(derived)]
                    A,
                }
            ),
        ] {
            let error = parse_schema(&input).err().expect("invalid member modifier");
            assert!(error.to_string().contains("derived"), "{error}");
        }
        let input = parse_quote!(
            #[wire(local, doc = "Local derived values.")]
            struct Values(#[wire(derived, local, name = "depth", doc = "Sample depth.")] u8);
        );
        assert!(parse_schema(&input).unwrap().items[0].role == ItemRole::Derived);
    }

    #[test]
    fn definition_keys_are_unambiguous_across_roles() {
        for input in [
            parse_quote!(
                #[wire(spec = A, version = 0)]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A, id = "s@1")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A, name = "a/b")]
                struct S;
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_computed(derived, id = "raw", domain = Numeric, doc = "Normalized value.")]
                struct S {
                    /// Encoded value.
                    #[wire(domain = Numeric)]
                    raw: u8,
                }
            ),
            parse_quote!(
                #[wire(spec = A)]
                #[wire_scope(group, doc = "Record group.")]
                #[wire_transient(flag, rename = "group", domain = Flag, doc = "Presence of a group.")]
                struct S;
            ),
        ] {
            assert!(expand_wire_schema(&input).is_err());
        }
        let alias = parse_quote! {
            #[wire(name = "a/b", id = "header", spec = A)]
            #[wire_computed(derived, rename = "raw", id = "normalized", domain = Numeric, doc = "Normalized value.")]
            struct S { #[wire(domain = Numeric, doc = "Encoded value.")] raw: u8 }
        };
        expand_wire_schema(&alias).unwrap();
    }

    #[test]
    fn indexed_enums_need_explicit_unambiguous_keys() {
        for input in [
            parse_quote!(
                #[inspect(ascii_case_insensitive)]
                enum E {
                    A,
                }
            ),
            parse_quote!(
                #[inspect(table = "e", ascii_case_insensitive)]
                enum E {
                    A = 1,
                }
            ),
            parse_quote!(
                #[inspect(table = "e", ascii_case_insensitive, ascii_case_insensitive)]
                enum E {
                    #[inspect(value = "a")]
                    A,
                }
            ),
            parse_quote!(
                enum E {
                    #[inspect(value = 1)]
                    A,
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    A,
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    #[inspect(range = 1..3)]
                    A(u8),
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    #[inspect(range = 3..=1)]
                    A(u8),
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    #[inspect(range = 1..=3)]
                    A,
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    #[inspect(none, value = 1)]
                    A,
                }
            ),
            parse_quote!(
                #[inspect(table = "e")]
                enum E {
                    #[inspect(none, label = "x")]
                    A,
                }
            ),
        ] {
            assert!(values::expand_inspect_label(&input).is_err());
        }
    }
}
