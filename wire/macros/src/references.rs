use proc_macro2::{Ident, TokenStream};
use quote::quote;
use syn::{Error, Expr, LitStr, Meta, Path, Token, punctuated::Punctuated};

use super::{ItemRole, extract_str_lit, ungroup};

fn path(expr: &Expr) -> syn::Result<Path> {
    match ungroup(expr) {
        Expr::Path(p) if p.qself.is_none() => Ok(p.path.clone()),
        _ => Err(Error::new_spanned(expr, "expected a Rust path")),
    }
}

fn numbered(s: &str) -> bool {
    s.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

// Subparts of ISO documents can have their own annexes, e.g. 4.A.
fn annex_number(s: &str) -> bool {
    let mut parts = s.split('.');
    let first = parts.next().unwrap_or_default();
    let letter = if numbered(first) {
        parts.next().unwrap_or_default()
    } else {
        first
    };
    letter.len() == 1 && letter.as_bytes()[0].is_ascii_uppercase() && parts.all(numbered)
}

// Schema documents identify a named type, optionally followed by a
// local element or attribute. Keep this separate from numbered clauses.
fn xsd_component(s: &str) -> bool {
    fn name(s: &str) -> bool {
        let mut bytes = s.bytes();
        bytes
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_')
            && bytes.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
    }
    match s.split_once('/') {
        Some((ty, member)) => name(ty) && name(member.strip_prefix('@').unwrap_or(member)),
        None => name(s),
    }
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
        || annex.is_some_and(annex_number)
        || s.strip_prefix("XSD ").is_some_and(xsd_component)
        || item.is_some_and(|x| {
            let (section, index) = x.split_once('-').map_or((x, None), |(a, b)| (a, Some(b)));
            (numbered(section) || annex_number(section)) && index.is_none_or(numbered)
        })
    {
        Ok(LitStr::new(&s, syn::spanned::Spanned::span(expr)))
    } else {
        Err(Error::new_spanned(
            expr,
            "expected a section number, annex, appendix, table, figure or XSD component",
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

    pub fn inheritable(&self) -> bool {
        let inherited = |role: &Option<Ident>| {
            role.as_ref()
                .is_none_or(|id| id == "Syntax" || id == "Semantics")
        };
        (self.spec.is_some() && self.direct.is_empty())
            || self.direct.iter().any(|(role, _)| inherited(role))
            || self.additional.iter().any(|(_, role, _)| inherited(role))
    }

    #[cfg(test)]
    pub fn cites_table(&self) -> bool {
        self.direct
            .iter()
            .map(|(role, _)| role)
            .chain(self.additional.iter().map(|(_, role, _)| role))
            .any(|role| role.as_ref().is_some_and(|id| id == "ValueTable"))
    }

    fn clause_spec<'a>(&'a self, parent: Option<&'a Path>, loc: &LitStr) -> syn::Result<&'a Path> {
        self.spec
            .as_ref()
            .or(parent)
            .ok_or_else(|| Error::new_spanned(loc, "clause requires a field or container spec"))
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
            let spec = self.clause_spec(parent, loc)?;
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

pub(super) enum FieldSource {
    Local,
    Direct,
    Inherited,
}

// Parse and emit the same spelling. Only the declared domains can appear in
// generated code, independently of which features are enabled by the caller.
macro_rules! domains {
    ($($name:ident),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub(super) enum Domain { $($name),+ }

        impl Domain {
            fn parse(expr: &Expr) -> syn::Result<Self> {
                match path(expr)?.require_ident()?.to_string().as_str() {
                    $(stringify!($name) => Ok(Self::$name),)+
                    _ => Err(Error::new_spanned(
                        expr, concat!("expected a wire value domain: ", stringify!($($name),+)),
                    )),
                }
            }

            fn tokens(self) -> TokenStream {
                match self {
                    $(Self::$name => quote!(::wire_codec::ValueDomain::$name),)+
                }
            }
        }
    };
}

domains!(
    Code, Negotiated, Numeric, Flag, Bitmask, Fixed, Reserved, Identifier, Text, Structure, Bytes,
    Contextual, Opaque,
);

/// A table interprets a code, while a quantity describes a measurement.
/// A field cannot bind both, regardless of the order of its attributes.
enum Binding {
    Values(Path),
    Contextual(Vec<Path>),
    Quantity(Ident),
}

#[derive(Default)]
pub(super) struct Metadata {
    pub refs: References,
    policy: Option<Ident>,
    note: Option<String>,
    binding: Option<Binding>,
    fallback: Option<Path>,
    domain: Option<Domain>,
}

impl Metadata {
    pub fn parse(&mut self, meta: &Meta) -> syn::Result<bool> {
        match meta {
            Meta::Path(p) if p.is_ident("local") || p.is_ident("direct_only") => {
                set(&mut self.policy, p.require_ident()?.clone(), meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("note") => {
                set(&mut self.note, extract_str_lit(&nv.value)?, meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("values") => {
                self.bind(Binding::Values(path(&nv.value)?), meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("contextual_values") => {
                self.bind(Binding::Contextual(vec![path(&nv.value)?]), meta)?;
            }
            Meta::List(list) if list.path.is_ident("contextual_values") => {
                let tables =
                    list.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
                if tables.is_empty() {
                    return Err(Error::new_spanned(
                        meta,
                        "expected at least one value table",
                    ));
                }
                self.bind(Binding::Contextual(tables.into_iter().collect()), meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("fallback_values") => {
                set(&mut self.fallback, path(&nv.value)?, meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("domain") => {
                set(&mut self.domain, Domain::parse(&nv.value)?, meta)?;
            }
            Meta::NameValue(nv) if nv.path.is_ident("quantity") => {
                let quantity = path(&nv.value)?.require_ident()?.clone();
                self.bind(Binding::Quantity(quantity), meta)?;
            }
            _ => return self.refs.parse(meta),
        }
        Ok(true)
    }

    pub fn is_local(&self) -> bool {
        self.policy.as_ref().is_some_and(|p| p == "local")
    }

    fn bind(&mut self, binding: Binding, meta: &Meta) -> syn::Result<()> {
        if self.binding.is_some() {
            return Err(Error::new_spanned(
                meta,
                "a field can declare only one binding (`values`, `contextual_values` or `quantity`)",
            ));
        }
        self.binding = Some(binding);
        Ok(())
    }

    pub fn has_table(&self) -> bool {
        matches!(
            self.binding,
            Some(Binding::Values(_) | Binding::Contextual(_))
        )
    }

    pub fn alternatives(&self) -> &[Path] {
        match &self.binding {
            Some(Binding::Contextual(tables)) => tables,
            _ => &[],
        }
    }

    /// Resolve once, before both token generation and the source inventory.
    /// A unit, a citation or the Rust storage type alone cannot determine a domain.
    pub fn resolve_domain(&mut self, role: ItemRole, ident: &Ident) -> syn::Result<()> {
        if let Some(fallback) = self.fallback.take() {
            match &mut self.binding {
                Some(Binding::Contextual(tables)) if tables.len() == 1 => tables.push(fallback),
                _ => {
                    return Err(Error::new_spanned(
                        fallback,
                        "fallback_values requires one contextual_values table",
                    ));
                }
            }
        }
        let domain = match (&self.binding, self.domain) {
            (Some(Binding::Contextual(_)), None | Some(Domain::Contextual))
                if matches!(role, ItemRole::Stored | ItemRole::Transient) =>
            {
                Some(Domain::Contextual)
            }
            (Some(Binding::Contextual(_)), _) => {
                return Err(Error::new_spanned(
                    ident,
                    "contextual_values requires a stored or transient contextual field",
                ));
            }
            (None, domain) => domain,
            (Some(Binding::Values(_)), None | Some(Domain::Code)) => Some(Domain::Code),
            (Some(Binding::Values(_)), Some(Domain::Negotiated)) => Some(Domain::Negotiated),
            (Some(Binding::Values(table)), _) => {
                return Err(Error::new_spanned(
                    table,
                    "a value table requires a Code or Negotiated domain",
                ));
            }
            (Some(Binding::Quantity(_)), None | Some(Domain::Numeric)) => Some(Domain::Numeric),
            (Some(Binding::Quantity(quantity)), _) => {
                return Err(Error::new_spanned(
                    quantity,
                    "a quantity requires a numeric domain",
                ));
            }
        };
        self.domain = match (role, domain) {
            (ItemRole::Scope, Some(_)) => {
                return Err(Error::new_spanned(ident, "a scope has no value domain"));
            }
            (ItemRole::Opaque, None | Some(Domain::Opaque)) => Some(Domain::Opaque),
            (ItemRole::Opaque, _) => {
                return Err(Error::new_spanned(
                    ident,
                    "an opaque field cannot declare an interpreted domain",
                ));
            }
            (_, domain) => domain,
        };
        Ok(())
    }

    #[cfg(test)]
    pub fn domain(&self) -> Option<Domain> {
        self.domain
    }

    /// A value table describes code points, not the field itself. Only
    /// syntax and semantics are inherited, as in NodeSemantics::sources.
    pub fn field_source(&self, owner: &Self) -> Option<FieldSource> {
        if self.is_local() {
            Some(FieldSource::Local)
        } else if !self.refs.is_empty() {
            Some(FieldSource::Direct)
        } else {
            owner.refs.inheritable().then_some(FieldSource::Inherited)
        }
    }

    /// Check the actual derive input, including declarations emitted by other
    /// macros. Source inventory uses the same rules for disabled modules.
    pub fn definition_problems(
        &self,
        doc: Option<&str>,
        owner: Option<(&Self, ItemRole)>,
    ) -> impl Iterator<Item = &'static str> {
        // Keep the check narrow. Normative text may discuss receiver behaviour.
        fn implementation_detail(text: &str) -> bool {
            let lower = text.to_ascii_lowercase();
            [
                "yams",
                "this parser",
                "this reader",
                "this decoder",
                "this implementation",
                "parser accepts",
                "parser stores",
                "implementation grouping",
            ]
            .iter()
            .any(|phrase| lower.contains(phrase))
        }

        let standard = !self.is_local();
        let (missing_source, source_message) = match owner {
            Some((owner, _)) => (
                self.field_source(owner).is_none(),
                "requires a direct or inherited source, or an explicit local definition",
            ),
            None => (
                standard && self.refs.is_empty(),
                "requires a source or an explicit local definition",
            ),
        };
        // Classify the field at the declaration that knows its role. Scopes
        // group children and a local owner may still contain sourced fields.
        let standard_value =
            standard && !missing_source && owner.is_some_and(|(_, role)| role != ItemRole::Scope);
        [
            (
                doc.map_or(owner.is_some(), |s| s.trim().is_empty()),
                "requires a nonempty summary",
            ),
            (
                doc.is_some_and(|s| s.contains('§')),
                "embeds its citation in its summary",
            ),
            (
                standard && doc.is_some_and(implementation_detail),
                "describes implementation behavior in its summary",
            ),
            (
                standard && self.note.as_deref().is_some_and(implementation_detail),
                "describes implementation behavior in its note",
            ),
            (missing_source, source_message),
            (
                standard_value && self.domain.is_none(),
                "requires a value domain: declare `domain = ...`, `values = T` or `quantity = Q`",
            ),
            (
                standard_value && self.domain == Some(Domain::Code) && !self.has_table(),
                "declares `domain = Code` without a value table: bind `values = T`, a table citation alone is insufficient",
            ),
        ]
        .into_iter()
        .filter_map(|(invalid, message)| invalid.then_some(message))
    }

    pub fn validate(&self, doc: Option<&str>, owner: Option<&Self>) -> syn::Result<()> {
        // Every direct clause uses the same default document. The source
        // inventory does not emit tokens, so resolve it here as well.
        if let Some((_, loc)) = self.refs.direct.first() {
            self.refs
                .clause_spec(owner.and_then(|m| m.refs.spec.as_ref()), loc)?;
        }
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        if self.is_local() {
            if doc.is_none_or(|s| s.trim().is_empty()) {
                return Err(Error::new_spanned(
                    policy,
                    "local definitions require a summary",
                ));
            }
            if !self.refs.is_empty() || self.has_table() {
                return Err(Error::new_spanned(
                    policy,
                    "local definitions cannot cite external sources or value tables",
                ));
            }
        } else if owner.is_none() || self.refs.is_empty() {
            return Err(Error::new_spanned(
                policy,
                "direct_only requires a field with its own reference",
            ));
        }
        Ok(())
    }

    pub fn tokens(&self, doc: Option<&str>, parent: Option<&Path>) -> syn::Result<TokenStream> {
        let policy = if self.is_local() {
            quote!(Local)
        } else if self.policy.is_some() {
            quote!(DirectOnly)
        } else {
            quote!(Inherit)
        };
        let summary = option(doc);
        let note = option(self.note.as_ref());
        let domain = option(self.domain.map(Domain::tokens));
        let (table, measure) = match &self.binding {
            Some(Binding::Values(ty)) => (Some(ty), None),
            Some(Binding::Quantity(q)) => (None, Some(q)),
            None | Some(Binding::Contextual(_)) => (None, None),
        };
        let alternatives = self.alternatives();
        let quantity = option(measure.map(|q| quote!(::wire_codec::FieldQuantity::#q)));
        let refs = self.refs.tokens(parent, "Semantics")?;
        let values = option(table.map(|ty| quote!(<#ty as ::wire_codec::InspectValues>::TABLE)));
        Ok(quote! {
            &::wire_codec::Semantics {
                citation_policy: ::wire_codec::CitationPolicy::#policy,
                summary: #summary, note: #note, refs: #refs, domain: #domain,
                values: #values, quantity: #quantity,
                contextual_values: &[#(<#alternatives as ::wire_codec::InspectValues>::TABLE),*],
            }
        })
    }
}
