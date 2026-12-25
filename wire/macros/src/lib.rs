use proc_macro::TokenStream;
use proc_macro2::{Ident, Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, Fields, Lit, Meta, Token, parse::Parser,
    parse_macro_input, punctuated::Punctuated, spanned::Spanned,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ItemRole {
    Stored,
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
}

impl SchemaItem {
    fn role_tokens(&self) -> TokenStream2 {
        match self.role {
            ItemRole::Stored => quote!(::wire_codec::FieldRole::Stored),
            ItemRole::Transient => quote!(::wire_codec::FieldRole::Transient),
            ItemRole::Opaque => quote!(::wire_codec::FieldRole::Opaque),
            ItemRole::Scope => quote!(::wire_codec::FieldRole::Scope),
            ItemRole::Computed => quote!(::wire_codec::FieldRole::Computed),
        }
    }

    fn handle_type_tokens(&self) -> TokenStream2 {
        match self.role {
            ItemRole::Stored | ItemRole::Transient | ItemRole::Opaque => {
                quote!(::wire_codec::FieldSpec)
            }
            ItemRole::Scope => quote!(::wire_codec::ScopeSpec),
            ItemRole::Computed => quote!(::wire_codec::ComputedSpec),
        }
    }

    fn handle_ctor_tokens(&self, desc_expr: TokenStream2) -> TokenStream2 {
        match self.role {
            ItemRole::Stored | ItemRole::Transient | ItemRole::Opaque => {
                quote!(::wire_codec::FieldSpec::from_static(#desc_expr))
            }
            ItemRole::Scope => quote!(::wire_codec::ScopeSpec::from_static(#desc_expr)),
            ItemRole::Computed => quote!(::wire_codec::ComputedSpec::from_static(#desc_expr)),
        }
    }

    fn descriptor_tokens(&self) -> TokenStream2 {
        let name = &self.wire_name;
        let rust_name = self.rust_ident.to_string();
        let role = self.role_tokens();
        let display = self.display.to_tokens();
        let unit = match &self.unit {
            Some(u) => quote!(::core::option::Option::Some(#u)),
            None => quote!(::core::option::Option::None),
        };
        let doc = match &self.doc {
            Some(d) => quote!(::core::option::Option::Some(#d)),
            None => quote!(::core::option::Option::None),
        };
        quote! {
            ::wire_codec::FieldDescriptor {
                name: #name,
                rust_name: #rust_name,
                role: #role,
                display: #display,
                unit: #unit,
                doc: #doc,
            }
        }
    }
}

#[derive(Default)]
struct FieldModifiers {
    rename: Option<String>,
    display: DisplayMode,
    unit: Option<String>,
    doc: Option<String>,
    skip: bool,
}

fn apply_modifier_meta(mods: &mut FieldModifiers, meta: &Meta) -> syn::Result<()> {
    match meta {
        Meta::Path(path) => {
            if path.is_ident("hex") {
                mods.display = DisplayMode::Hex;
            } else if path.is_ident("binary") || path.is_ident("bin") {
                mods.display = DisplayMode::Binary;
            } else if path.is_ident("fourcc") {
                mods.display = DisplayMode::FourCc;
            } else if path.is_ident("skip") {
                mods.skip = true;
            } else {
                return Err(Error::new_spanned(
                    path,
                    "unknown wire modifier (expected `hex`, `binary`, `fourcc`, `skip`, `rename = ...`, `unit = ...`, or `doc = ...`)",
                ));
            }
        }
        Meta::NameValue(nv) => {
            let val = extract_str_lit(&nv.value)?;
            if nv.path.is_ident("rename") || nv.path.is_ident("name") {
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

fn extract_str_lit(expr: &Expr) -> syn::Result<String> {
    if let Expr::Lit(el) = expr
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
    if mods.skip {
        return Ok(None);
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
    if mods.skip {
        return Err(Error::new_spanned(
            attr,
            "`skip` is only valid on fields and enum variants",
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
///   - `#[wire(name = "custom_root_name")]`
///   - `#[wire(variant_scopes)]` derives a snake_case scope for each enum variant.
///     Variant attributes can rename the wire path, document it or skip an opaque
///     fallback. Discriminants and shared framing stay explicit on the enum.
///   - `#[wire_scope(ident, rename = "...", doc = "...")]`
///   - `#[wire_transient(ident, rename = "...", hex, binary, fourcc, unit = "...", doc = "...")]`
///   - `#[wire_opaque(ident, rename = "...", doc = "...")]`
///   - `#[wire_computed(ident, rename = "...", unit = "...", doc = "...")]`
/// - Struct fields (named & tuple):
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

fn expand_wire_schema(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let struct_ident = &input.ident;
    let vis = &input.vis;
    let mut root_wire_name = to_snake_case(&struct_ident.to_string());
    let root_doc = extract_first_doc_line(&input.attrs);

    let mut extra_items = Vec::new();
    let mut variant_scopes = false;

    for attr in &input.attrs {
        if attr.path().is_ident("wire") {
            let metas: Punctuated<Meta, Token![,]> =
                attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
            for meta in &metas {
                if let Meta::NameValue(nv) = meta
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
                    if mods.skip {
                        continue;
                    }
                    let wire_name = mods.rename.unwrap_or_else(|| ident.to_string());
                    items.push(SchemaItem {
                        rust_ident: ident,
                        wire_name,
                        role: ItemRole::Stored,
                        display: mods.display,
                        unit: mods.unit,
                        doc: mods.doc,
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
                    if mods.skip {
                        continue;
                    }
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
                        role: ItemRole::Stored,
                        display: mods.display,
                        unit: mods.unit,
                        doc: mods.doc,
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

    let companion_ident = format_ident!("__{}WireFields", struct_ident);
    let root_rust_name = struct_ident.to_string();
    let root_doc_tokens = match &root_doc {
        Some(d) => quote!(::core::option::Option::Some(#d)),
        None => quote!(::core::option::Option::None),
    };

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

    let static_desc_defs = items.iter().zip(&static_desc_idents).map(|(item, s_id)| {
        let desc = item.descriptor_tokens();
        quote!(static #s_id: ::wire_codec::FieldDescriptor = #desc;)
    });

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
                doc: #root_doc_tokens,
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
#[proc_macro_derive(InspectLabel, attributes(inspect))]
pub fn derive_inspect_label(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match expand_inspect_label(&input) {
        Ok(ts) => ts.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

fn expand_inspect_label(input: &DeriveInput) -> syn::Result<TokenStream2> {
    let enum_ident = &input.ident;
    let Data::Enum(de) = &input.data else {
        return Err(Error::new_spanned(
            enum_ident,
            "`InspectLabel` derive only supports enums",
        ));
    };

    let mut rename_rule = RenameRule::Verbatim;
    for attr in &input.attrs {
        if attr.path().is_ident("inspect") {
            let metas = Punctuated::<Meta, Token![,]>::parse_terminated
                .parse2(attr.meta.require_list()?.tokens.clone())?;
            for meta in &metas {
                if let Meta::NameValue(nv) = meta
                    && nv.path.is_ident("rename_all")
                {
                    let val = extract_str_lit(&nv.value)?;
                    rename_rule = RenameRule::from_str(&val, nv.value.span())?;
                } else {
                    return Err(Error::new_spanned(
                        meta,
                        "enum `#[inspect(...)]` only supports `rename_all = \"...\"`",
                    ));
                }
            }
        }
    }

    let mut arms = Vec::with_capacity(de.variants.len());
    for variant in &de.variants {
        let v_ident = &variant.ident;
        let mut custom_label: Option<String> = None;
        let mut is_none = false;

        for attr in &variant.attrs {
            if attr.path().is_ident("inspect") {
                let metas = Punctuated::<Meta, Token![,]>::parse_terminated
                    .parse2(attr.meta.require_list()?.tokens.clone())?;
                for meta in &metas {
                    match meta {
                        Meta::Path(p) if p.is_ident("none") => {
                            is_none = true;
                        }
                        Meta::NameValue(nv) if nv.path.is_ident("label") => {
                            custom_label = Some(extract_str_lit(&nv.value)?);
                        }
                        other => {
                            return Err(Error::new_spanned(
                                other,
                                "variant `#[inspect(...)]` expects `label = \"...\"` or `none`",
                            ));
                        }
                    }
                }
            }
        }

        let pat = match &variant.fields {
            Fields::Unit => quote!(Self::#v_ident),
            Fields::Unnamed(_) => quote!(Self::#v_ident(..)),
            Fields::Named(_) => quote!(Self::#v_ident { .. }),
        };

        let rhs = if is_none {
            quote!(::core::option::Option::None)
        } else {
            let text = custom_label.unwrap_or_else(|| rename_rule.apply(&v_ident.to_string()));
            quote!(::core::option::Option::Some(::std::borrow::Cow::Borrowed(#text)))
        };

        arms.push(quote!(#pat => #rhs));
    }

    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        impl #impl_generics ::wire_codec::InspectLabel for #enum_ident #ty_generics #where_clause {
            fn inspect_label(&self) -> ::core::option::Option<::std::borrow::Cow<'static, str>> {
                match self {
                    #(#arms,)*
                }
            }
        }
    })
}
