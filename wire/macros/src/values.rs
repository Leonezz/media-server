use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::{
    Attribute, Data, DeriveInput, Error, Expr, Fields, Lit, Meta, RangeLimits, Token,
    punctuated::Punctuated, spanned::Spanned,
};

use super::{
    RenameRule, extract_first_doc_line, extract_str_lit,
    references::{References, option},
    ungroup,
};

fn attributes(attrs: &[Attribute]) -> syn::Result<Vec<Meta>> {
    let mut result = Vec::new();
    for attr in attrs.iter().filter(|a| a.path().is_ident("inspect")) {
        result.extend(attr.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?);
    }
    Ok(result)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    Number(u64, u64),
    Text(String),
}

impl Key {
    fn exact(expr: &Expr) -> syn::Result<Self> {
        if let Expr::Lit(lit) = ungroup(expr)
            && let Lit::Str(s) = &lit.lit
        {
            return Ok(Self::Text(s.value()));
        }
        let n = number(expr)?;
        Ok(Self::Number(n, n))
    }

    fn range(expr: &Expr) -> syn::Result<Self> {
        if let Expr::Range(r) = ungroup(expr)
            && let (Some(start), RangeLimits::Closed(_), Some(end)) = (&r.start, &r.limits, &r.end)
        {
            let (a, b) = (number(start)?, number(end)?);
            if a <= b {
                return Ok(Self::Number(a, b));
            }
        }
        Err(Error::new_spanned(
            expr,
            "expected an inclusive range such as 10..=15",
        ))
    }

    fn tokens(&self) -> TokenStream {
        match self {
            Self::Number(a, b) if a == b => quote!(::wire_codec::ValueKey::Exact(#a)),
            Self::Number(a, b) => quote!(::wire_codec::ValueKey::Range(#a, #b)),
            Self::Text(s) => quote!(::wire_codec::ValueKey::Text(#s)),
        }
    }
}

fn number(expr: &Expr) -> syn::Result<u64> {
    if let Expr::Lit(el) = ungroup(expr)
        && let Lit::Int(n) = &el.lit
    {
        return n.base10_parse();
    }
    Err(Error::new_spanned(
        expr,
        "expected a non-negative integer literal",
    ))
}

fn status(expr: &Expr) -> syn::Result<Ident> {
    if let Expr::Path(p) = ungroup(expr) {
        let id = p.path.require_ident()?;
        let kind = match id.to_string().as_str() {
            "assigned" => "Assigned",
            "reserved" => "Reserved",
            "unspecified" => "Unspecified",
            "unassigned" => "Unassigned",
            "deprecated" => "Deprecated",
            "private" => "Private",
            "dynamic" => "Dynamic",
            _ => return Err(Error::new_spanned(id, "unknown value status")),
        };
        return Ok(Ident::new(kind, id.span()));
    }
    Err(Error::new_spanned(expr, "expected a value status"))
}

#[derive(Default)]
struct Variant {
    keys: Vec<Key>,
    refs: References,
    label: Option<String>,
    status: Option<Ident>,
    skip: bool,
}

impl Variant {
    fn parse(variant: &syn::Variant, indexed: bool) -> syn::Result<Self> {
        let mut row = Self::default();
        for meta in attributes(&variant.attrs)? {
            match &meta {
                Meta::Path(p) if p.is_ident("none") && !row.skip => row.skip = true,
                Meta::NameValue(nv) if nv.path.is_ident("label") && row.label.is_none() => {
                    row.label = Some(extract_str_lit(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("value") => {
                    row.keys.push(Key::exact(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("range") => {
                    row.keys.push(Key::range(&nv.value)?);
                }
                Meta::NameValue(nv) if nv.path.is_ident("status") && row.status.is_none() => {
                    row.status = Some(status(&nv.value)?);
                }
                _ if row.refs.parse(&meta)? => {}
                _ => return Err(Error::new_spanned(meta, "invalid inspect variant option")),
            }
        }
        if row.skip && row.label.is_some() {
            return Err(Error::new_spanned(
                variant,
                "a hidden variant cannot have a label",
            ));
        }
        if !indexed || row.skip {
            if !row.keys.is_empty() || row.status.is_some() || !row.refs.is_empty() {
                return Err(Error::new_spanned(
                    variant,
                    "value metadata requires a table and a visible variant",
                ));
            }
        } else if row.keys.is_empty() {
            let (_, discriminant) = variant.discriminant.as_ref().ok_or_else(|| {
                Error::new_spanned(
                    variant,
                    "provide a wire value, range or explicit discriminant",
                )
            })?;
            row.keys.push(Key::exact(discriminant)?);
        }
        Ok(row)
    }

    fn lookup(&self, variant: &syn::Variant, pattern: &TokenStream) -> syn::Result<TokenStream> {
        let name = &variant.ident;
        if self.skip {
            return Ok(quote!(#pattern => ::core::option::Option::None));
        }
        let table = quote!(<Self as ::wire_codec::InspectValues>::TABLE);
        if matches!(variant.fields, Fields::Unit) {
            match self.keys.as_slice() {
                [Key::Number(a, b)] if a == b => return Ok(quote!(#pattern => #table.lookup(#a))),
                [Key::Text(text)] => return Ok(quote!(#pattern => #table.lookup_text(#text))),
                _ => {
                    return Err(Error::new_spanned(
                        variant,
                        "a unit variant needs one exact code",
                    ));
                }
            }
        }
        if let Fields::Unnamed(fields) = &variant.fields
            && fields.unnamed.len() == 1
        {
            let mut patterns = Vec::new();
            for key in &self.keys {
                let Key::Number(a, b) = key else {
                    return Err(Error::new_spanned(
                        variant,
                        "a payload variant needs numeric keys",
                    ));
                };
                patterns.push(if a == b { quote!(#a) } else { quote!(#a..=#b) });
            }
            // An out-of-domain payload must not resolve to some other variant.
            return Ok(quote! {
                Self::#name(raw) => match u64::from(*raw) {
                    code @ (#(#patterns)|*) => #table.lookup(code),
                    _ => ::core::option::Option::None,
                }
            });
        }
        Err(Error::new_spanned(
            variant,
            "expected a unit, a single numeric payload or inspect(none)",
        ))
    }
}

pub(super) fn expand_inspect_label(input: &DeriveInput) -> syn::Result<TokenStream> {
    let enum_ident = &input.ident;
    let Data::Enum(de) = &input.data else {
        return Err(Error::new_spanned(
            enum_ident,
            "`InspectLabel` derive only supports enums",
        ));
    };
    let mut rename_rule = RenameRule::Verbatim;
    let mut table = None;
    let mut entries = Vec::new();
    let mut refs = References::default();
    for meta in attributes(&input.attrs)? {
        match &meta {
            Meta::NameValue(nv) if nv.path.is_ident("rename_all") => {
                rename_rule = RenameRule::from_str(&extract_str_lit(&nv.value)?, nv.value.span())?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("table") && table.is_none() => {
                table = Some(extract_str_lit(&nv.value)?);
            }
            Meta::NameValue(nv) if nv.path.is_ident("reserved") => {
                // Closed enums reject these codes. Include them in the field's
                // table without introducing a constructible reserved variant.
                let key = match ungroup(&nv.value) {
                    Expr::Range(_) => Key::range(&nv.value)?,
                    _ => {
                        let n = number(&nv.value)?;
                        Key::Number(n, n)
                    }
                };
                let code = key.tokens();
                entries.push((
                    key,
                    quote! {
                        ::wire_codec::ValueInfo {
                            key: #code, label: "Reserved", summary: ::core::option::Option::None,
                            status: ::wire_codec::ValueStatus::Reserved, refs: &[],
                        }
                    },
                ));
            }
            _ if refs.parse(&meta)? => {}
            _ => return Err(Error::new_spanned(meta, "invalid inspect table option")),
        }
    }
    if table.is_none() && !entries.is_empty() {
        return Err(Error::new_spanned(
            enum_ident,
            "reserved codes require an inspect table",
        ));
    }
    if table.is_none() && !refs.is_empty() {
        return Err(Error::new_spanned(
            enum_ident,
            "references require an inspect table",
        ));
    }

    let mut labels = Vec::new();
    let mut lookups = Vec::new();
    for variant in &de.variants {
        let name = &variant.ident;
        let pattern = match &variant.fields {
            Fields::Unit => quote!(Self::#name),
            Fields::Unnamed(_) => quote!(Self::#name(..)),
            Fields::Named(_) => quote!(Self::#name { .. }),
        };
        let row = Variant::parse(variant, table.is_some())?;
        if table.is_some() {
            lookups.push(row.lookup(variant, &pattern)?);
        }
        if row.skip {
            labels.push(quote!(#pattern => ::core::option::Option::None));
            continue;
        }
        let label = row
            .label
            .unwrap_or_else(|| rename_rule.apply(&name.to_string()));
        labels.push(
            quote!(#pattern => ::core::option::Option::Some(::std::borrow::Cow::Borrowed(#label))),
        );
        if table.is_some() {
            let summary = option(extract_first_doc_line(&variant.attrs));
            let citations = row.refs.tokens(refs.spec.as_ref(), "ValueTable")?;
            let status = row
                .status
                .unwrap_or_else(|| Ident::new("Assigned", name.span()));
            for key in row.keys {
                let code = key.tokens();
                entries.push((
                    key,
                    quote! {
                        ::wire_codec::ValueInfo {
                            key: #code, label: #label, summary: #summary,
                            status: ::wire_codec::ValueStatus::#status, refs: #citations,
                        }
                    },
                ));
            }
        }
    }

    let (impl_generics, ty_generics, where_clause) = input.generics.split_for_impl();
    let mut table_impl = TokenStream::new();
    let mut lookup_impl = TokenStream::new();
    if let Some(table) = table {
        let refs = refs.tokens(None, "ValueTable")?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let entries = entries.into_iter().map(|(_, tokens)| tokens);
        table_impl = quote! {
            const _: () = {
                static TABLE: ::wire_codec::ValueTable =
                    ::wire_codec::ValueTable::new(#table, #refs, &[#(#entries),*]);
                impl #impl_generics ::wire_codec::InspectValues for #enum_ident #ty_generics #where_clause {
                    const TABLE: &'static ::wire_codec::ValueTable = &TABLE;
                }
            };
        };
        lookup_impl = quote! {
            fn value_info(&self) -> ::core::option::Option<&'static ::wire_codec::ValueInfo> {
                match self { #(#lookups,)* }
            }
        };
    }
    Ok(quote! {
        #table_impl
        impl #impl_generics ::wire_codec::InspectLabel for #enum_ident #ty_generics #where_clause {
            fn inspect_label(&self) -> ::core::option::Option<::std::borrow::Cow<'static, str>> {
                match self { #(#labels,)* }
            }
            #lookup_impl
        }
    })
}
