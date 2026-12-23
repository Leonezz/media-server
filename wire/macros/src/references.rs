use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::{Error, Expr, LitStr, Meta, Path, Token, punctuated::Punctuated};

use super::extract_str_lit;

fn path(expr: &Expr) -> syn::Result<Path> {
    match expr {
        Expr::Path(p) if p.qself.is_none() => Ok(p.path.clone()),
        _ => Err(Error::new_spanned(expr, "expected a Rust path")),
    }
}

fn numbered(s: &str) -> bool {
    s.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

fn clause(expr: &Expr) -> syn::Result<LitStr> {
    let s = extract_str_lit(expr)?;
    let annex = s
        .strip_prefix("Annex ")
        .or_else(|| s.strip_prefix("Appendix "));
    let item = s
        .strip_prefix("Table ")
        .or_else(|| s.strip_prefix("Figure "));
    if numbered(&s)
        || annex.is_some_and(|x| {
            let (letter, rest) = x.split_once('.').map_or((x, None), |(a, b)| (a, Some(b)));
            letter.len() == 1
                && letter.as_bytes()[0].is_ascii_uppercase()
                && rest.is_none_or(numbered)
        })
        || item.is_some_and(|x| x.split('-').all(numbered))
    {
        Ok(LitStr::new(&s, syn::spanned::Spanned::span(expr)))
    } else {
        Err(Error::new_spanned(
            expr,
            "expected a section number, annex, appendix, table or figure",
        ))
    }
}

fn role(ident: &Ident) -> syn::Result<Ident> {
    let name = match ident.to_string().as_str() {
        "syntax" => "Syntax",
        "semantics" => "Semantics",
        "constraint" => "Constraint",
        "table" | "value_table" => "ValueTable",
        "informative" => "Informative",
        _ => return Err(Error::new_spanned(ident, "unknown reference role")),
    };
    Ok(Ident::new(name, ident.span()))
}

fn set<T>(dst: &mut Option<T>, value: T, meta: &Meta) -> syn::Result<()> {
    if dst.replace(value).is_some() {
        return Err(Error::new_spanned(meta, "duplicate metadata option"));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct References {
    pub spec: Option<Path>,
    direct: Vec<(Option<Ident>, LitStr)>,
    additional: Vec<(Path, Option<Ident>, Option<LitStr>)>,
}

impl References {
    /// Parsing and resolution are separate so attributes can precede their default spec.
    pub fn parse(&mut self, meta: &Meta) -> syn::Result<bool> {
        match meta {
            Meta::NameValue(nv) if nv.path.is_ident("spec") => {
                set(&mut self.spec, path(&nv.value)?, meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("clause") => {
                self.direct.push((None, clause(&nv.value)?));
            }
            Meta::NameValue(nv)
                if ["syntax", "semantics", "constraint", "table", "informative"]
                    .iter()
                    .any(|k| nv.path.is_ident(k)) =>
            {
                self.direct.push((
                    Some(role(nv.path.get_ident().unwrap())?),
                    clause(&nv.value)?,
                ));
            }
            Meta::List(list) if list.path.is_ident("reference") => {
                let mut spec = None;
                let mut loc = None;
                let mut kind = None;
                for arg in list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)? {
                    let Meta::NameValue(nv) = &arg else {
                        return Err(Error::new_spanned(arg, "expected spec, role or clause"));
                    };
                    if nv.path.is_ident("spec") {
                        set(&mut spec, path(&nv.value)?, &arg)?;
                    } else if nv.path.is_ident("clause") {
                        set(&mut loc, clause(&nv.value)?, &arg)?;
                    } else if nv.path.is_ident("role") {
                        let p = path(&nv.value)?;
                        let id = p.require_ident()?;
                        set(&mut kind, role(id)?, &arg)?;
                    } else {
                        return Err(Error::new_spanned(arg, "expected spec, role or clause"));
                    }
                }
                let spec =
                    spec.ok_or_else(|| Error::new_spanned(list, "reference requires spec"))?;
                self.additional.push((spec, kind, loc));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub fn is_empty(&self) -> bool {
        self.spec.is_none() && self.direct.is_empty() && self.additional.is_empty()
    }

    #[cfg(test)]
    pub fn inheritable(&self) -> bool {
        let inherited = |role: &Option<Ident>| {
            role.as_ref()
                .is_none_or(|id| id == "Syntax" || id == "Semantics")
        };
        (self.spec.is_some() && self.direct.is_empty())
            || self.direct.iter().any(|(role, _)| inherited(role))
            || self.additional.iter().any(|(_, role, _)| inherited(role))
    }

    pub fn tokens(&self, parent: Option<&Path>, default_role: &str) -> syn::Result<TokenStream> {
        let default = Ident::new(default_role, proc_macro2::Span::call_site());
        let mut items = Vec::new();
        let mut push = |spec: &Path, kind: Option<&Ident>, loc: Option<&LitStr>| {
            let role = kind.unwrap_or(&default);
            let clause = option(loc);
            items.push(quote! {
                ::wire_codec::SpecRef {
                    spec: &#spec, clause: #clause, role: ::wire_codec::RefRole::#role,
                }
            });
        };
        if self.direct.is_empty()
            && let Some(spec) = &self.spec
        {
            push(spec, None, None);
        }
        for (kind, loc) in &self.direct {
            let spec = self.spec.as_ref().or(parent).ok_or_else(|| {
                Error::new_spanned(loc, "clause requires a field or container spec")
            })?;
            push(spec, kind.as_ref(), Some(loc));
        }
        for (spec, kind, loc) in &self.additional {
            push(spec, kind.as_ref(), loc.as_ref());
        }
        Ok(quote!(&[#(#items),*]))
    }
}

pub(super) fn option<T: quote::ToTokens>(x: Option<T>) -> TokenStream {
    match x {
        Some(value) => quote!(::core::option::Option::Some(#value)),
        None => quote!(::core::option::Option::None),
    }
}

#[derive(Default)]
pub(super) struct Metadata {
    pub refs: References,
    note: Option<String>,
    values: Option<Path>,
}

impl Metadata {
    pub fn parse(&mut self, meta: &Meta) -> syn::Result<bool> {
        match meta {
            Meta::NameValue(nv) if nv.path.is_ident("note") => {
                set(&mut self.note, extract_str_lit(&nv.value)?, meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("values") => {
                set(&mut self.values, path(&nv.value)?, meta)?;
            }
            _ => return self.refs.parse(meta),
        }
        Ok(true)
    }

    pub fn tokens(&self, doc: Option<&str>, parent: Option<&Path>) -> syn::Result<TokenStream> {
        let summary = option(doc);
        let note = option(self.note.as_ref());
        let refs = self.refs.tokens(parent, "Semantics")?;
        let values = option(
            self.values
                .as_ref()
                .map(|ty| quote!(<#ty as ::wire_codec::InspectValues>::TABLE)),
        );
        Ok(quote! {
            &::wire_codec::Semantics {
                summary: #summary, note: #note, refs: #refs, values: #values,
            }
        })
    }
}
