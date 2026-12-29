//! Static definitions. Resolve metadata from the declaring schema and raw value
//! on demand, including for plain integer fields and trees grafted after parsing.
//!
//! Citations are statically resolved Rust paths. Invalid locations and
//! orphan clauses are rejected when the schema is derived.
//!
//! ```compile_fail
//! #[derive(wire_codec::WireSchema)]
//! #[wire(syntax = "5.1")]
//! struct NoDocument;
//! ```
//!
//! ```compile_fail
//! #[derive(wire_codec::WireSchema)]
//! #[wire(semantics = "look in the specification")]
//! struct InvalidClause;
//! ```
//!
//! Macro-generated fields follow the same source and summary requirements.
//!
//! ```compile_fail
//! macro_rules! record {
//!     ($field:ident) => {
//!         #[derive(wire_codec::WireSchema)]
//!         #[wire(local, doc = "Grouped events.")]
//!         #[wire_transient($field, doc = "Event index.")]
//!         struct Event;
//!     };
//! }
//! record!(index);
//! ```
//!
//! A generated field cannot borrow its container's summary.
//!
//! ```compile_fail
//! # static EXAMPLE: wire_codec::Spec = wire_codec::Spec {
//! #     publisher: wire_codec::Publisher::Other("Test"), id: "Events", edition: "1",
//! #     title: "Event syntax", url: None, kind: wire_codec::DocumentKind::Specification,
//! # };
//! macro_rules! record {
//!     ($field:ident) => {
//!         #[derive(wire_codec::WireSchema)]
//!         #[wire(spec = EXAMPLE, syntax = "3", doc = "An event.")]
//!         #[wire_transient($field)]
//!         struct Event;
//!     };
//! }
//! record!(index);
//! ```
//!
//! A field's value source must actually supply a table.
//!
//! ```compile_fail
//! # static EXAMPLE: wire_codec::Spec = wire_codec::Spec {
//! #     publisher: wire_codec::Publisher::Other("Test"), id: "Codes", edition: "1",
//! #     title: "Example codes", url: None, kind: wire_codec::DocumentKind::Specification,
//! # };
//! #[derive(wire_codec::WireSchema)]
//! #[wire(spec = EXAMPLE)]
//! struct InvalidTable {
//!     #[wire(values = u8, doc = "Payload type.")]
//!     kind: u8,
//! }
//! ```
//!
//! Even a valid code table cannot be attached to a numeric measurement.
//!
//! ```compile_fail
//! # static EXAMPLE: wire_codec::Spec = wire_codec::Spec {
//! #     publisher: wire_codec::Publisher::Other("Test"), id: "Codes", edition: "1",
//! #     title: "Example codes", url: None, kind: wire_codec::DocumentKind::Specification,
//! # };
//! #[derive(wire_codec::InspectLabel)]
//! #[inspect(table = "demo.code")]
//! enum Code { First = 1 }
//! #[derive(wire_codec::WireSchema)]
//! #[wire(spec = EXAMPLE)]
//! struct Header {
//!     #[wire(domain = Numeric, values = Code, doc = "Clock ticks.")]
//!     ticks: u32,
//! }
//! ```
//!
//! Overlapping ranges are invalid even if no consumer queries the table.
//!
//! ```compile_fail
//! #[derive(wire_codec::InspectLabel)]
//! #[inspect(table = "demo.overlap")]
//! enum Ambiguous {
//!     #[inspect(range = 1..=3)] Reserved(u8),
//!     #[inspect(value = 3)] Other,
//! }
//! ```

use std::borrow::Cow;

use super::{FieldDescriptor, NodeId, NodeStatus, SyntaxNode, SyntaxTree, SyntaxValue};

/// A document identifier is local to its publisher. Revisions are immutable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Spec {
    pub publisher: Publisher,
    pub id: &'static str,
    pub edition: &'static str,
    pub title: &'static str,
    pub url: Option<&'static str>,
    pub kind: DocumentKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Publisher {
    Ietf,
    ItuT,
    IsoIec,
    Etsi,
    Atsc,
    Scte,
    Iana,
    Ieee,
    W3c,
    Cncf,
    Aomedia,
    WebM,
    Adobe,
    Apple,
    Id3,
    Xiph,
    Veovera,
    Other(&'static str),
}

/// Form of the cited evidence, independent of how a schema uses it.
/// A specification or RFC can be informational, obsolete or superseded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DocumentKind {
    Specification,
    /// An RFC Editor HTML publication with numeric section anchors.
    Rfc,
    Draft,
    Registry,
    TechnicalNote,
    ReferenceImplementation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RefRole {
    Syntax,
    Semantics,
    Constraint,
    ValueTable,
    Informative,
}

/// A document-level reference has no clause. Role is part of its identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpecRef {
    pub spec: &'static Spec,
    pub clause: Option<&'static str>,
    pub role: RefRole,
}

impl Spec {
    pub const fn reference(&'static self, role: RefRole, clause: Option<&'static str>) -> SpecRef {
        SpecRef {
            spec: self,
            clause,
            role,
        }
    }
}

impl SpecRef {
    /// Short citation for a known edition. The edition is always available on
    /// `spec`, including when different editions share a citation string.
    pub fn citation(&self) -> String {
        let Some(clause) = self.clause else {
            return self.spec.id.to_owned();
        };
        let prefix = if clause.starts_with(|c: char| c.is_ascii_digit()) {
            "§"
        } else {
            ""
        };
        format!("{} {prefix}{clause}", self.spec.id)
    }

    /// Never manufacture table, figure or publisher-specific deep links.
    pub fn url(&self) -> Option<Cow<'static, str>> {
        let url = self.spec.url?;
        if self.spec.kind == DocumentKind::Rfc
            && let Some(section) = self.clause
            && section
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(Cow::Owned(format!("{url}#section-{section}")));
        }
        Some(Cow::Borrowed(url))
    }

    fn same_reference(&self, other: &Self) -> bool {
        self.spec.publisher == other.spec.publisher
            && self.spec.id == other.spec.id
            && self.spec.edition == other.spec.edition
            && self.clause == other.clause
            && self.role == other.role
    }
}

/// Encoded values, independent of any label, translation or Rust discriminant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueKey {
    Exact(u64),
    /// Inclusive endpoints as written in code-point registries.
    Range(u64, u64),
    Text(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueStatus {
    Assigned,
    Reserved,
    Unspecified,
    Unassigned,
    Deprecated,
    Private,
    Dynamic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValueInfo {
    pub key: ValueKey,
    pub label: &'static str,
    pub summary: Option<&'static str>,
    pub status: ValueStatus,
    pub refs: &'static [SpecRef],
}

/// A table covers a single code space. Missing entries carry no implicit meaning.
/// Identify an entry by table name and key. Several codes may share a label.
#[derive(Debug, PartialEq, Eq, Hash)]
pub struct ValueTable {
    pub name: &'static str,
    pub refs: &'static [SpecRef],
    entries: &'static [ValueInfo],
}

impl ValueTable {
    /// Numeric keys are sorted and non-overlapping. Text codes are matched literally.
    pub const fn new(
        name: &'static str,
        refs: &'static [SpecRef],
        entries: &'static [ValueInfo],
    ) -> Self {
        assert!(!name.is_empty() && !entries.is_empty(), "empty value table");
        let mut i = 0;
        let mut last = None;
        while i < entries.len() {
            let entry = &entries[i];
            assert!(!entry.label.is_empty(), "empty value label");
            let (start, end) = match entry.key {
                ValueKey::Exact(n) => (n, n),
                ValueKey::Range(a, b) => (a, b),
                ValueKey::Text(text) => {
                    assert!(last.is_none(), "mixed key types");
                    if i > 0
                        && let ValueKey::Text(prev) = entries[i - 1].key
                    {
                        assert!(text_before(prev, text), "duplicate or unsorted text key");
                    }
                    i += 1;
                    continue;
                }
            };
            assert!(i == 0 || last.is_some(), "mixed key types");
            assert!(start <= end, "reversed value range");
            if let Some(prev) = last {
                assert!(prev < start, "overlapping or unsorted value keys");
            }
            last = Some(end);
            i += 1;
        }
        Self {
            name,
            refs,
            entries,
        }
    }

    /// Build a sorted view of a registry in a constant expression. This keeps
    /// registration order independent of the index. `new` still validates it.
    pub const fn sorted<const N: usize>(mut entries: [ValueInfo; N]) -> [ValueInfo; N] {
        let mut i = 1;
        while i < N {
            let mut j = i;
            while j > 0 {
                let before = match (entries[j].key, entries[j - 1].key) {
                    (ValueKey::Text(a), ValueKey::Text(b)) => text_before(a, b),
                    (
                        ValueKey::Exact(a) | ValueKey::Range(a, _),
                        ValueKey::Exact(b) | ValueKey::Range(b, _),
                    ) => a < b,
                    _ => panic!("mixed key types"),
                };
                if !before {
                    break;
                }
                entries.swap(j, j - 1);
                j -= 1;
            }
            i += 1;
        }
        entries
    }

    pub const fn entries(&self) -> &'static [ValueInfo] {
        self.entries
    }

    pub fn lookup(&self, code: u64) -> Option<&'static ValueInfo> {
        use std::cmp::Ordering;
        let index = self
            .entries
            .binary_search_by(|e| match e.key {
                ValueKey::Exact(n) => n.cmp(&code),
                ValueKey::Range(lo, _) if code < lo => Ordering::Greater,
                ValueKey::Range(_, hi) if code > hi => Ordering::Less,
                ValueKey::Range(..) => Ordering::Equal,
                ValueKey::Text(_) => Ordering::Greater,
            })
            .ok()?;
        Some(&self.entries[index])
    }

    pub fn lookup_text(&self, text: &str) -> Option<&'static ValueInfo> {
        let index = self
            .entries
            .binary_search_by(|e| match e.key {
                ValueKey::Text(s) => s.cmp(text),
                _ => std::cmp::Ordering::Less,
            })
            .ok()?;
        Some(&self.entries[index])
    }
}

// str::cmp is not const. Keep the same byte ordering as lookup_text.
const fn text_before(a: &str, b: &str) -> bool {
    let mut i = 0;
    while i < a.len() && i < b.len() {
        if a.as_bytes()[i] != b.as_bytes()[i] {
            return a.as_bytes()[i] < b.as_bytes()[i];
        }
        i += 1;
    }
    a.len() < b.len()
}

pub trait InspectValues {
    const TABLE: &'static ValueTable;
}

/// Whether a definition can use the enclosing schema as evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CitationPolicy {
    /// Include the owner's syntax and semantics after any field references.
    Inherit,
    /// The field has its own references and the owner's clauses do not apply.
    DirectOnly,
    /// A documented implementation detail with no external definition.
    Local,
}

/// What a complete scalar measures. Independent of its spelling, display
/// radix, and storage role. A declaration does not prove the bytes exist
/// or that the corresponding clock is available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FieldQuantity {
    /// Declared byte count of the following payload, excluding framing.
    PayloadBytes,
    /// Signed difference between presentation and decode time in milliseconds.
    CompositionOffsetMs,
}

/// How the owner defines a field's values. Independent of storage, display
/// format and whether a table lookup succeeded for a particular input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueDomain {
    /// A code space defined by a specification or registry. Its lookup
    /// table can be absent or cover only part of the code space.
    Code,
    /// A session or profile binding can supply or override the meaning.
    /// A static table, if present, describes assignments before negotiation.
    Negotiated,
    /// A number, count or measurement. See `quantity` for its precise meaning.
    Numeric,
    /// Bytes or text deliberately left uninterpreted by this syntax owner.
    Opaque,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Semantics {
    pub summary: Option<&'static str>,
    /// A short condition, independent of whether a validator was run.
    pub note: Option<&'static str>,
    pub citation_policy: CitationPolicy,
    pub refs: &'static [SpecRef],
    /// None for structural scopes and fields with no declared domain.
    pub domain: Option<ValueDomain>,
    pub values: Option<&'static ValueTable>,
    pub quantity: Option<FieldQuantity>,
}

impl Semantics {
    pub const NONE: Self = Self {
        summary: None,
        note: None,
        citation_policy: CitationPolicy::Inherit,
        refs: &[],
        domain: None,
        values: None,
        quantity: None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefOrigin {
    Value,
    Table,
    Field,
    Schema,
}

#[derive(Debug, Clone, Copy)]
pub struct NodeSemantics {
    pub field: &'static FieldDescriptor,
    pub value: Option<&'static ValueInfo>,
}

impl FieldDescriptor {
    /// Browse a definition without a parsed tree. Pass a wire value only if it
    /// was read completely. An unresolved code retains its field and table.
    pub fn resolve(&'static self, raw: Option<&SyntaxValue>) -> NodeSemantics {
        let value = self.semantics.values.and_then(|table| match raw? {
            SyntaxValue::UInt(n) => table.lookup(*n),
            SyntaxValue::Int(n) => table.lookup(u64::try_from(*n).ok()?),
            SyntaxValue::Bool(b) => table.lookup(u64::from(*b)),
            SyntaxValue::Text(s) => table.lookup_text(s),
            _ => None,
        });
        NodeSemantics { field: self, value }
    }
}

impl SyntaxNode {
    /// Consult only the declared code space. A truncated read has no complete code.
    pub fn value_info(&self) -> Option<&'static ValueInfo> {
        self.semantics().value
    }

    pub fn semantics(&self) -> NodeSemantics {
        self.desc
            .resolve((self.status != NodeStatus::Truncated).then_some(&self.value))
    }
}

impl SyntaxTree {
    pub fn semantics(&self, id: NodeId) -> Option<NodeSemantics> {
        self.get(id).map(SyntaxNode::semantics)
    }
}

impl NodeSemantics {
    /// All associations, including duplicates from different levels. Inheritance
    /// is limited to syntax and semantics and can be disabled per definition.
    pub fn sources(&self) -> impl Iterator<Item = (RefOrigin, &'static SpecRef)> + Clone {
        let semantics = self.field.semantics;
        let own = if self.field.owner.is_some() {
            RefOrigin::Field
        } else {
            RefOrigin::Schema
        };
        [
            (RefOrigin::Value, self.value.map_or(&[][..], |v| v.refs)),
            (
                RefOrigin::Table,
                semantics.values.map_or(&[][..], |t| t.refs),
            ),
            (own, semantics.refs),
        ]
        .into_iter()
        .flat_map(|(origin, refs)| refs.iter().map(move |r| (origin, r)))
        .chain(
            self.field
                .owner
                .filter(|_| semantics.citation_policy == CitationPolicy::Inherit)
                .into_iter()
                .flat_map(|owner| owner.semantics.refs)
                .filter(|r| matches!(r.role, RefRole::Syntax | RefRole::Semantics))
                .map(|r| (RefOrigin::Schema, r)),
        )
    }

    /// Most specific first, with no allocation for a set of a few citations.
    pub fn refs(&self) -> impl Iterator<Item = &'static SpecRef> {
        let all = self.sources().map(|(_, r)| r);
        let previous = all.clone();
        all.enumerate().filter_map(move |(i, r)| {
            (!previous.clone().take(i).any(|p| p.same_reference(r))).then_some(r)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InspectLabel, WireSchema};

    #[derive(InspectLabel)]
    #[inspect(table = "test.media_kind")]
    enum Tag {
        #[inspect(value = "video", status = private)]
        Video,
        #[inspect(value = "audio")]
        Audio,
        #[inspect(none)]
        Unknown,
    }

    static FIRST: Spec = Spec {
        publisher: Publisher::Other("Test"),
        id: "Code",
        edition: "1",
        title: "Codes",
        url: None,
        kind: DocumentKind::Specification,
    };

    #[derive(WireSchema)]
    #[wire(spec = FIRST)]
    #[wire_transient(tag, values = Tag, doc = "Textual media type.")]
    struct Header;

    #[test]
    fn generated_fields_keep_their_domains_without_parsing_a_sample() {
        macro_rules! schema {
            ($binding:ident) => {
                #[derive(WireSchema)]
                #[wire(spec = FIRST)]
                #[wire_transient(lookup, domain = $binding, values = Tag, doc = "Binding with defaults.")]
                #[wire_transient(kind, domain = Code, doc = "Record type code.")]
                #[wire_transient(count, quantity = PayloadBytes, doc = "Payload byte count.")]
                #[wire_opaque(bytes, doc = "Uninterpreted payload.")]
                #[wire_computed(extra, doc = "Derived value.")]
                struct Entry;
            }
        }
        schema!(Negotiated);
        assert_eq!(
            Header::F.tag.descriptor().semantics.domain,
            Some(ValueDomain::Code)
        );
        let meta = Entry::F.lookup.descriptor().semantics;
        assert_eq!(meta.domain, Some(ValueDomain::Negotiated));
        assert_eq!(meta.values, Header::F.tag.descriptor().semantics.values);
        assert_eq!(
            Entry::F.kind.descriptor().semantics.domain,
            Some(ValueDomain::Code)
        );
        assert!(Entry::F.kind.descriptor().semantics.values.is_none());
        assert_eq!(
            Entry::F.count.descriptor().semantics.domain,
            Some(ValueDomain::Numeric)
        );
        assert_eq!(
            Entry::F.bytes.descriptor().semantics.domain,
            Some(ValueDomain::Opaque)
        );
        assert_eq!(Entry::F.extra.descriptor().semantics.domain, None);
        assert_eq!(Entry::SCHEMA.root.descriptor().semantics.domain, None);
    }

    #[test]
    fn normalized_text_lookup_uses_the_token_even_when_two_spellings_map_to_one_variant() {
        use crate::{InspectTextReader, PlainTextReader, TextCursor};

        let parse = |token: &str| match token {
            "video" | "alias" => Ok(Tag::Video),
            _ => Err("bad token"),
        };
        for (source, token, expected) in [
            ("v&#105;deo", "video", Tag::Video.value_info()),
            ("ali&#97;s", "alias", None),
        ] {
            let input = format!("片段{source}");
            let raw = &input["片段".len()..];
            let mut plain = PlainTextReader::new(&input);
            let mut trace = InspectTextReader::new_root(Header::SCHEMA.root, &input);
            let result = {
                let decoded = token.to_owned();
                assert!(matches!(
                    plain.try_map_token(Header::F.tag, raw, &decoded, parse),
                    Ok(Tag::Video)
                ));
                trace.try_map_token(Header::F.tag, raw, &decoded, parse)
            };
            let report = trace.finish(result);
            assert!(matches!(report.parsed, Ok(Tag::Video)));
            let node = report.tree.find_by_path("tag").unwrap();
            assert_eq!(&input[node.span.byte_range()], source);
            assert_eq!(node.value, SyntaxValue::Text(token.into()));
            assert_eq!(node.value_info(), expected);
        }
    }

    #[test]
    fn text_codes_are_literal_and_independent_of_enum_order() {
        let field = Header::F.tag.descriptor();
        let table = field.semantics.values.unwrap();
        assert_eq!(table.entries()[0].key, ValueKey::Text("audio"));
        assert_eq!(Tag::Audio.value_info(), table.lookup_text("audio"));
        assert_eq!(
            Tag::Video.value_info().unwrap().status,
            ValueStatus::Private
        );
        assert!(Tag::Unknown.value_info().is_none());
        assert!(table.lookup_text("Video").is_none());
        assert!(table.lookup(0).is_none());
        assert_eq!(
            field
                .resolve(Some(&SyntaxValue::Text("video".into())))
                .value,
            Tag::Video.value_info()
        );
        assert!(field.resolve(None).value.is_none());
    }

    #[test]
    fn same_clause_on_another_edition_or_with_another_role_is_distinct() {
        static NEXT: Spec = Spec {
            edition: "2",
            ..FIRST
        };
        #[derive(WireSchema)]
        #[wire(spec = FIRST, syntax = "3", semantics = "3")]
        #[wire_transient(code, spec = NEXT, syntax = "3", doc = "Versioned code.")]
        #[wire_transient(extension, direct_only, spec = NEXT, syntax = "4", doc = "Second-edition extension.")]
        #[wire_computed(missing, local, doc = "Reports an unavailable decoder input.")]
        struct Versioned;
        let facts = Versioned::F.code.descriptor().resolve(None);
        let items: Vec<_> = facts.refs().map(|r| (r.spec.edition, r.role)).collect();
        assert_eq!(
            items,
            [
                ("2", RefRole::Syntax),
                ("1", RefRole::Syntax),
                ("1", RefRole::Semantics),
            ]
        );
        let extension = Versioned::F.extension.descriptor().resolve(None);
        assert_eq!(
            extension.sources().collect::<Vec<_>>(),
            [(
                RefOrigin::Field,
                &NEXT.reference(RefRole::Syntax, Some("4"))
            )]
        );
        let local = Versioned::F.missing.descriptor().resolve(None);
        assert!(local.field.owner.is_some());
        assert_eq!(local.field.semantics.citation_policy, CitationPolicy::Local);
        assert!(local.refs().next().is_none());
        assert_eq!(Semantics::NONE.citation_policy, CitationPolicy::Inherit);
    }
}
