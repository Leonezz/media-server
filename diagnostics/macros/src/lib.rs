//! Attribute expansion for `yams-diagnostics`.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::quote;
use syn::{
    Attribute, Error, Fields, Ident, ItemEnum, Meta, Result, Token, Type, Variant,
    parse_macro_input, parse_quote, punctuated::Punctuated,
};

/// Mark individual unit variants with `#[context]` or `#[context(from = E)]`.
/// Place this attribute before `#[derive(Debug, thiserror::Error)]`. Each
/// selected variant gets its own `#[source] yams_diagnostics::ContextError`.
/// Use `#[context(from = E, diagnostic)]` to keep E's reviewed diagnostic
/// alongside the conversion site. This requires E to implement `Diagnostic`.
/// Supply at most one automatic conversion per source type. For ambiguous
/// sources, select the variant with `ResultExt::at`, `diagnose` or `ctx`.
#[proc_macro_attribute]
pub fn with_context(args: TokenStream, input: TokenStream) -> TokenStream {
    parse_macro_input!(args as syn::parse::Nothing);
    let item = parse_macro_input!(input as ItemEnum);
    expand(item)
        .unwrap_or_else(Error::into_compile_error)
        .into()
}

fn expand(mut item: ItemEnum) -> Result<TokenStream2> {
    let name = &item.ident;
    let (impl_generics, ty_generics, where_clause) = item.generics.split_for_impl();
    let mut arms = Vec::new();
    let mut conversions = Vec::new();

    for variant in &mut item.variants {
        let Some(index) = variant.attrs.iter().position(is_context) else {
            continue;
        };
        let marker = variant.attrs.remove(index);
        let from = parse_source(&marker)?;
        validate(variant)?;

        let id = &variant.ident;
        let cfg = variant
            .attrs
            .iter()
            .filter_map(|attr| cfg_guard(&attr.meta).transpose())
            .collect::<Result<Vec<_>>>()?;
        variant.fields = Fields::Unnamed(parse_quote!(
            (#[source]
            ::yams_diagnostics::ContextError)
        ));
        arms.push(quote! {
            #(#[#cfg])*
            Self::#id(context) => ::core::option::Option::Some((
                ::core::concat!(::core::stringify!(#name), "::", ::core::stringify!(#id)),
                context,
            )),
        });

        if let Some(Conversion { source, diagnostic }) = from {
            let mut generics = item.generics.clone();
            generics.make_where_clause().predicates.push(parse_quote!(
                #source: ::core::error::Error + ::core::marker::Send + ::core::marker::Sync + 'static
            ));
            let convert = if diagnostic {
                generics.make_where_clause().predicates.push(parse_quote!(
                    #source: ::yams_diagnostics::Diagnostic
                ));
                quote!(::yams_diagnostics::ContextError::wrap_diagnostic(source, Self::#id))
            } else {
                quote!(::yams_diagnostics::ContextError::new(source).into_variant(Self::#id))
            };
            let (from_generics, _, from_where) = generics.split_for_impl();
            conversions.push(quote! {
                #(#[#cfg])*
                impl #from_generics ::core::convert::From<#source> for #name #ty_generics #from_where {
                    #[track_caller]
                    fn from(source: #source) -> Self {
                        #convert
                    }
                }
            });
        }
    }

    Ok(quote! {
        #item

        impl #impl_generics ::yams_diagnostics::HasContext for #name #ty_generics #where_clause {
            fn context_mut(&mut self) -> ::core::option::Option<(
                &'static str,
                &mut ::yams_diagnostics::ContextError,
            )> {
                match self {
                    #(#arms)*
                    #[allow(unreachable_patterns)]
                    _ => ::core::option::Option::None,
                }
            }
        }

        #(#conversions)*
    })
}

fn is_context(attr: &Attribute) -> bool {
    attr.path().is_ident("context")
}

// Only availability gates belong on generated match arms and impls. A
// cfg_attr can mix them with variant-only attributes such as error(...).
fn cfg_guard(meta: &Meta) -> Result<Option<Meta>> {
    if meta.path().is_ident("cfg") {
        return Ok(Some(meta.clone()));
    }
    let Meta::List(list) = meta else {
        return Ok(None);
    };
    if !list.path.is_ident("cfg_attr") {
        return Ok(None);
    }
    let args = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?;
    let mut args = args.iter();
    let predicate = args
        .next()
        .ok_or_else(|| Error::new_spanned(list, "missing cfg predicate"))?;
    let gates = args
        .filter_map(|arg| cfg_guard(arg).transpose())
        .collect::<Result<Vec<_>>>()?;
    Ok((!gates.is_empty()).then(|| parse_quote!(cfg_attr(#predicate, #(#gates),*))))
}

struct Conversion {
    source: Type,
    diagnostic: bool,
}

fn parse_source(marker: &Attribute) -> Result<Option<Conversion>> {
    if matches!(marker.meta, Meta::Path(_)) {
        return Ok(None);
    }
    marker.parse_args_with(|input: syn::parse::ParseStream<'_>| {
        let key: Ident = input.parse()?;
        if key != "from" {
            return Err(Error::new_spanned(key, "expected `from = SourceType`"));
        }
        input.parse::<Token![=]>()?;
        let source = input.parse()?;
        let diagnostic = if input.parse::<Option<Token![,]>>()?.is_some() && !input.is_empty() {
            let option: Ident = input.parse()?;
            if option != "diagnostic" {
                return Err(Error::new_spanned(option, "expected `diagnostic`"));
            }
            input.parse::<Option<Token![,]>>()?;
            true
        } else {
            false
        };
        Ok(Some(Conversion { source, diagnostic }))
    })
}

fn validate(variant: &Variant) -> Result<()> {
    if !matches!(variant.fields, Fields::Unit) || variant.discriminant.is_some() {
        return Err(Error::new_spanned(
            variant,
            "#[context] requires a unit variant without a discriminant",
        ));
    }
    for attr in &variant.attrs {
        if is_context(attr) {
            return Err(Error::new_spanned(attr, "duplicate #[context]"));
        }
        if attr.path().is_ident("error")
            && attr
                .parse_args::<Ident>()
                .is_ok_and(|id| id == "transparent")
        {
            return Err(Error::new_spanned(
                attr,
                "#[error(transparent)] skips the context in the source chain",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_malformed_markers_and_conflicting_fields() {
        for variant in [
            "#[context] Read(String)",
            "#[context] Read { source: String }",
            "#[context] Read = 1",
            "#[context] #[context] Read",
            "#[context()] Read",
            "#[context(debug)] Read",
            "#[context(from = A, from = B)] Read",
            "#[context(diagnostic)] Read",
            "#[context(from = A, display)] Read",
            "#[context(from = A, diagnostic, diagnostic)] Read",
            "#[context(from = A, diagnostic = true)] Read",
            "#[context] #[error(transparent)] Read",
        ] {
            let item = syn::parse_str(&format!("enum Failure {{ {variant} }}")).unwrap();
            assert!(expand(item).is_err(), "accepted {variant}");
        }
    }
}
