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
//!         #[wire_transient($field, domain = Numeric, doc = "Event index.")]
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
//!         #[wire_transient($field, domain = Numeric)]
//!         struct Event;
//!     };
//! }
//! record!(index);
//! ```
//!
//! A generated field needs a domain even when it cites a table.
//!
//! ```compile_fail
//! # static EXAMPLE: wire_codec::Spec = wire_codec::Spec {
//! #     publisher: wire_codec::Publisher::Other("Test"), id: "Codes", edition: "1",
//! #     title: "Example codes", url: None, kind: wire_codec::DocumentKind::Specification,
//! # };
//! macro_rules! record {
//!     ($field:ident) => {
//!         #[derive(wire_codec::WireSchema)]
//!         #[wire(spec = EXAMPLE)]
//!         struct Record {
//!             #[wire(table = "Table 4", doc = "Format code.")]
//!             $field: u8,
//!         }
//!     };
//! }
//! record!(format);
//! ```
//!
//! The same rule applies to conditional declarations. A Code requires a lookup.
//!
//! ```compile_fail
//! # static EXAMPLE: wire_codec::Spec = wire_codec::Spec {
//! #     publisher: wire_codec::Publisher::Other("Test"), id: "Codes", edition: "1",
//! #     title: "Example codes", url: None, kind: wire_codec::DocumentKind::Specification,
//! # };
//! #[derive(wire_codec::WireSchema)]
//! #[wire(spec = EXAMPLE)]
//! #[cfg_attr(all(), wire_transient(mode, domain = Code, doc = "Mode code."))]
//! struct Header;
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
//!
//! ASCII-insensitive tables cannot assign two spellings of the same token.
//!
//! ```compile_fail
//! #[derive(wire_codec::InspectLabel)]
//! #[inspect(table = "demo.transport", ascii_case_insensitive)]
//! enum Transport {
//!     #[inspect(value = "TCP")] Tcp,
//!     #[inspect(value = "tCp")] Other,
//! }
//! ```

use std::{borrow::Cow, cmp::Ordering};

use super::{FieldDescriptor, FieldSpec, NodeId, NodeStatus, SyntaxNode, SyntaxTree, SyntaxValue};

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
    /// The standard explicitly prohibits this code, independent of parser policy.
    Forbidden,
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
    ascii_case_insensitive: bool,
}

impl ValueTable {
    /// Numeric keys are sorted and non-overlapping. Text codes are matched literally.
    pub const fn new(
        name: &'static str,
        refs: &'static [SpecRef],
        entries: &'static [ValueInfo],
    ) -> Self {
        Self::checked(name, refs, entries, false)
    }

    /// For grammars that ignore ASCII case. Keys retain their registered spelling
    /// and must be unique and ordered after folding ASCII letters to lowercase.
    pub const fn new_ascii_case_insensitive(
        name: &'static str,
        refs: &'static [SpecRef],
        entries: &'static [ValueInfo],
    ) -> Self {
        Self::checked(name, refs, entries, true)
    }

    const fn checked(
        name: &'static str,
        refs: &'static [SpecRef],
        entries: &'static [ValueInfo],
        ascii_case_insensitive: bool,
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
                        assert!(
                            text_cmp(prev, text, ascii_case_insensitive).is_lt(),
                            "duplicate or unsorted text key"
                        );
                    }
                    i += 1;
                    continue;
                }
            };
            assert!(!ascii_case_insensitive, "ASCII matching requires text keys");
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
            ascii_case_insensitive,
        }
    }

    /// Build a sorted view of a registry in a constant expression. This keeps
    /// registration order independent of the index. `new` still validates it.
    pub const fn sorted<const N: usize>(entries: [ValueInfo; N]) -> [ValueInfo; N] {
        Self::sorted_by_key(entries, false)
    }

    /// Sort in the key order used by [`Self::new_ascii_case_insensitive`].
    pub const fn sorted_ascii_case_insensitive<const N: usize>(
        entries: [ValueInfo; N],
    ) -> [ValueInfo; N] {
        Self::sorted_by_key(entries, true)
    }

    const fn sorted_by_key<const N: usize>(
        mut entries: [ValueInfo; N],
        ascii_case_insensitive: bool,
    ) -> [ValueInfo; N] {
        let mut i = 1;
        while i < N {
            let mut j = i;
            while j > 0 {
                let before = match (entries[j].key, entries[j - 1].key) {
                    (ValueKey::Text(a), ValueKey::Text(b)) => {
                        text_cmp(a, b, ascii_case_insensitive).is_lt()
                    }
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
                ValueKey::Text(s) if self.ascii_case_insensitive => text_cmp(s, text, true),
                ValueKey::Text(s) => s.cmp(text),
                _ => std::cmp::Ordering::Less,
            })
            .ok()?;
        Some(&self.entries[index])
    }
}

// Share one ordering between constant table construction and binary search.
// Only ASCII letters fold. All other bytes, including UTF-8, compare literally.
const fn text_cmp(a: &str, b: &str, ascii_case_insensitive: bool) -> Ordering {
    let mut i = 0;
    while i < a.len() && i < b.len() {
        let (mut x, mut y) = (a.as_bytes()[i], b.as_bytes()[i]);
        if ascii_case_insensitive {
            x = x.to_ascii_lowercase();
            y = y.to_ascii_lowercase();
        }
        if x < y {
            return Ordering::Less;
        }
        if x > y {
            return Ordering::Greater;
        }
        i += 1;
    }
    if a.len() < b.len() {
        Ordering::Less
    } else if a.len() > b.len() {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

/// A single wire definition with code assignments determined by parsed context.
/// The handle cannot be used as a leaf without an explicit choice. All variants
/// retain the same field key, owner, display hints and syntax references.
#[derive(Debug, Clone, Copy)]
pub struct ContextualField<const N: usize = 1> {
    raw: FieldSpec,
    variants: &'static [FieldSpec; N],
}

impl<const N: usize> ContextualField<N> {
    #[doc(hidden)]
    pub const fn from_static(
        raw: &'static FieldDescriptor,
        variants: &'static [FieldSpec; N],
    ) -> Self {
        Self {
            raw: FieldSpec::from_static(raw),
            variants,
        }
    }

    /// The canonical schema entry, before the discriminator is known.
    pub const fn descriptor(self) -> &'static FieldDescriptor {
        self.raw.descriptor()
    }

    /// Keep the raw code without asserting a table assignment.
    pub const fn unresolved(self) -> FieldSpec {
        self.raw
    }

    /// Destructure all alternatives in declaration order. Changing the
    /// number of declared tables requires updating the selecting grammar.
    pub const fn variants(self) -> [FieldSpec; N] {
        *self.variants
    }

    /// Use the first table if applicable, or the fallback if one was declared.
    pub const fn when(self, applies: bool) -> FieldSpec {
        const {
            assert!(
                N == 1 || N == 2,
                "destructure multiple tables with variants()"
            )
        };
        if applies {
            self.variants[0]
        } else if N == 2 {
            self.variants[1]
        } else {
            self.unresolved()
        }
    }

    /// Resolve a field after reading a trailing discriminator with `select_fields`.
    pub const fn binding(self) -> (FieldSpec, FieldSpec) {
        self.binding_when(true)
    }

    pub const fn binding_when(self, applies: bool) -> (FieldSpec, FieldSpec) {
        (self.raw, self.when(applies))
    }
}

pub trait InspectValues {
    const TABLE: &'static ValueTable;
}

/// Declare a code space without introducing a second parser or a runtime enum.
/// Prefer deriving `InspectLabel` on an existing enum when it owns the codes.
/// Keys are sorted, mutually exclusive numeric codes or literal text tokens.
/// When the grammar ignores ASCII case, add `ascii_case_insensitive,` before
/// the entries. The table sorts those text keys at compile time.
/// A document with no section numbers can be cited with `None`.
///
/// ```
/// # static DOC: wire_codec::Spec = wire_codec::Spec {
/// #     publisher: wire_codec::Publisher::Other("Example"), id: "Media", edition: "1",
/// #     title: "Media types", url: None, kind: wire_codec::DocumentKind::Specification,
/// # };
/// use wire_codec::{InspectValues, ValueStatus};
/// wire_codec::value_table! {
///     pub(crate) Kind, "example.kind", DOC, "4.2",
///     [
///         (Exact(1), Assigned, "Audio", "An audio record."),
///         (Range(2, 3), Reserved, "Reserved", "Reserved for future use."),
///     ]
/// }
/// assert_eq!(Kind::TABLE.lookup(2).unwrap().status, ValueStatus::Reserved);
/// assert!(Kind::TABLE.lookup(4).is_none());
/// ```
///
/// Invalid tables fail during constant evaluation, including in unused types.
///
/// ```compile_fail
/// # static SPEC: wire_codec::Spec = wire_codec::Spec {
/// #     publisher: wire_codec::Publisher::Other("Test"), id: "T", edition: "1",
/// #     title: "Example", url: None, kind: wire_codec::DocumentKind::Specification,
/// # };
/// wire_codec::value_table! {
///     Overlap, "test.overlap", SPEC, None, [
///         (Range(1, 3), Reserved, "Reserved", "Set aside for future use."),
///         (Exact(3), Assigned, "Mode", "A conflicting assignment."),
///     ]
/// }
/// ```
#[macro_export]
macro_rules! value_table {
    (@clause None) => { ::core::option::Option::None };
    (@clause $clause:literal) => { ::core::option::Option::Some($clause) };
    (@table [] $name:expr, $refs:expr, $entries:expr) => {
        $crate::ValueTable::new($name, $refs, &$entries)
    };
    (@table [ascii_case_insensitive] $name:expr, $refs:expr, $entries:expr) => {
        $crate::ValueTable::new_ascii_case_insensitive(
            $name, $refs, &$crate::ValueTable::sorted_ascii_case_insensitive($entries)
        )
    };
    (
        $(#[$attr:meta])*
        $vis:vis $ty:ident, $name:literal, $spec:path, $clause:tt,
        $($matching:ident,)?
        [$(($key:ident($($arg:expr),+), $status:ident, $label:expr, $summary:expr)),+ $(,)?] $(,)?
    ) => {
        $(#[$attr])*
        $vis struct $ty;

        impl $crate::InspectValues for $ty {
            const TABLE: &'static $crate::ValueTable = {
                static TABLE: $crate::ValueTable = $crate::value_table!(@table [$($matching)?]
                    $name,
                    &[$spec.reference($crate::RefRole::ValueTable, $crate::value_table!(@clause $clause))],
                    [$($crate::ValueInfo {
                        key: $crate::ValueKey::$key($($arg),+),
                        label: $label,
                        summary: ::core::option::Option::Some($summary),
                        status: $crate::ValueStatus::$status,
                        refs: &[],
                    }),+]
                );
                &TABLE
            };
        }
    };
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
    /// A code space defined by a specification or registry. A standard
    /// field must bind a lookup table, which may cover only part of the space.
    Code,
    /// A session or profile binding can supply or override the meaning.
    /// A static table, if present, describes assignments before negotiation.
    Negotiated,
    /// A number, count or measurement. See `quantity` for its precise meaning.
    Numeric,
    /// A two-state predicate such as the presence of an optional field.
    Flag,
    /// Independently meaningful bits which may be set in combination.
    Bitmask,
    /// A prescribed literal, magic value or delimiter.
    Fixed,
    /// Bits or bytes set aside for future use, padding or alignment.
    Reserved,
    /// An identity or reference, even if represented by an integer.
    Identifier,
    /// Interpreted text, such as a name or a language tag.
    Text,
    /// A compound value defined by its constituent fields or elements.
    Structure,
    /// A byte string meaningful as a whole, such as a checksum.
    Bytes,
    /// Interpretation depends on another syntax element or selected context.
    /// The field definition identifies the required context.
    Contextual,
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
    /// None for schema roots, scopes and unclassified local definitions.
    pub domain: Option<ValueDomain>,
    pub values: Option<&'static ValueTable>,
    /// Tables the syntax owner may select. Only `values` applies to a concrete node.
    pub contextual_values: &'static [&'static ValueTable],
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
        contextual_values: &[],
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

    #[derive(WireSchema)]
    #[wire(local, doc = "One encoded string followed by its discriminator.")]
    #[wire_transient(raw, local, doc = "Encoded token bytes.")]
    #[wire_transient(kind, local, doc = "Discriminator following the token.")]
    struct Argument;

    fn argument(
        c: &mut impl crate::ByteCursor,
        index: u32,
        selected: impl FnOnce(&u8) -> bool,
    ) -> crate::WireCodecResult<u8> {
        c.delegated_text(
            Argument::SCHEMA.root,
            index,
            Header::F.tag,
            |c| {
                let bytes = c.bytes(Argument::F.raw, 5)?;
                let token =
                    std::str::from_utf8(&bytes).map_err(crate::WireCodecError::InvalidUtf8)?;
                Ok(token.to_owned())
            },
            |c, token| {
                assert_eq!(token.len(), 5);
                c.u8(Argument::F.kind)
            },
            selected,
        )
    }

    #[test]
    fn delegated_tokens_follow_dispatch_without_claiming_the_discriminator() {
        use crate::{BitCoding, ByteCursor, ByteReader, InspectByteReader};
        let data = bytes::Bytes::from_static(b"video0video1C7xTy1audio");
        let mut plain = ByteReader::from_bytes(data.clone());
        let mut traced = InspectByteReader::new_root(Header::SCHEMA.root, data);
        let final_result = (0..=3).try_for_each(|i| {
            let plain_result = argument(&mut plain, i, |_| panic!("plain reader resolved a role"));
            let traced_result = argument(&mut traced, i, |kind| *kind == b'1');
            assert_eq!(
                plain_result.as_ref().map_err(|e| e.to_string()),
                traced_result.as_ref().map_err(|e| e.to_string())
            );
            assert_eq!(plain.remaining(), traced.remaining());
            traced_result.map(|_| ())
        });
        let report = traced.finish(final_result);
        assert!(matches!(
            report.parsed,
            Err(crate::WireCodecError::UnexpectedEof { .. })
        ));
        let tree = report.tree;
        let roles: Vec<_> = tree
            .nodes
            .iter()
            .filter(|n| std::ptr::eq(n.desc, Header::F.tag.descriptor()))
            .collect();
        assert_eq!(roles.len(), 2);
        let known = roles[0];
        assert_eq!(known.index, Some(1));
        assert_eq!(known.coding, BitCoding::Group);
        assert_eq!(known.span.byte_range(), 6..11);
        assert!(matches!(
            known.value,
            SyntaxValue::Text(Cow::Borrowed("video"))
        ));
        assert_eq!(known.value_info().unwrap().key, ValueKey::Text("video"));
        let raw = tree.find_by_path("tag[1].raw").unwrap();
        assert_eq!(raw.parent, Some(known.id));
        assert_eq!(raw.span, known.span);
        assert!(matches!(
            raw.value,
            SyntaxValue::BytesRange { start: 6, len: 5 }
        ));
        assert_eq!(roles[1].index, Some(2));
        assert_eq!(roles[1].value, SyntaxValue::Group);
        assert!(roles[1].value_info().is_none());
        assert!(tree.find_by_path("argument[0].raw").is_some());
        assert!(tree.find_by_path("argument[3].raw").is_some());
        assert!(!format!("{tree:?}").contains("C7xTy"));
    }

    #[test]
    fn folded_and_exhausted_arguments_never_publish_a_role() {
        use crate::{ByteCursor, InspectByteReader, InspectOptions};
        let mut folded = InspectByteReader::new_root_with_options(
            Header::SCHEMA.root,
            bytes::Bytes::from_static(b"video1audio1"),
            InspectOptions::new().with_table_inline_limit(1),
        );
        let calls = std::cell::Cell::new(0);
        let rows = folded.table_entries(Argument::F.raw, 2, |c, i| {
            argument(c, i, |_| {
                calls.set(calls.get() + 1);
                true
            })
        });
        let report = folded.finish(rows);
        assert_eq!(report.parsed.unwrap(), [b'1', b'1']);
        assert_eq!(calls.get(), 1);
        assert_eq!(report.tree.omitted_entry_count(), 1);
        assert!(report.tree.find_by_path("tag[0]").is_some());
        assert!(report.tree.find_by_path("tag[1]").is_none());

        // Only the source and its raw child still fit. The later
        // discriminator consumes its byte but exhausts the node budget.
        let count = SyntaxTree::MAX_NODES - 3;
        let mut bytes = vec![0; count];
        bytes.extend_from_slice(b"video1");
        let mut exhausted = InspectByteReader::new_root(Header::SCHEMA.root, bytes.into());
        for _ in 0..count {
            exhausted.u8(Argument::F.kind).unwrap();
        }
        let parsed = argument(&mut exhausted, 2, |_| panic!("exhausted consumer"));
        assert_eq!(exhausted.remaining(), 0);
        let report = exhausted.finish(parsed);
        assert_eq!(report.parsed.unwrap(), b'1');
        assert!(report.tree.is_partial());
        assert!(report.tree.nodes.iter().all(|n| n.value_info().is_none()));
    }

    #[test]
    fn declared_tables_keep_wire_keys_and_distinguish_prohibitions_from_gaps() {
        const MAGIC: u8 = 0x80;
        crate::value_table! {
            Kind, "test.kind", FIRST, "Table 3", [
                (Range(0, 2), Reserved, "Reserved", "Reserved for later assignment."),
                (Exact(MAGIC as u64), Forbidden, "Forbidden", "This value shall not occur."),
            ]
        }
        crate::value_table! {
            Names, "test.names", FIRST, None, [
                (Text("A"), Assigned, "Audio", "Audio record."),
                (Text("V"), Assigned, "Video", "Video record."),
            ]
        }
        #[derive(WireSchema)]
        #[wire(spec = FIRST)]
        #[wire_transient(kind, values = Kind, doc = "Record type.")]
        #[wire_transient(name, values = Names, doc = "Record name.")]
        struct Record;
        let kind = Record::F.kind.descriptor();
        let facts = kind.resolve(Some(&SyntaxValue::UInt(128)));
        assert_eq!(facts.value.unwrap().status, ValueStatus::Forbidden);
        assert_eq!(facts.value.unwrap().key, ValueKey::Exact(128));
        assert!(facts.refs().any(|r| r.clause == Some("Table 3")));
        assert_eq!(Kind::TABLE.lookup(2).unwrap().status, ValueStatus::Reserved);
        assert!(Kind::TABLE.lookup(3).is_none());
        assert!(Kind::TABLE.lookup_text("128").is_none());
        let names = Record::F.name.descriptor().semantics.values.unwrap();
        assert_eq!(names.refs[0].clause, None);
        assert_eq!(names.lookup_text("A").unwrap().label, "Audio");
        assert!(names.lookup_text("a").is_none());
        assert!(names.lookup(65).is_none());
    }

    #[test]
    fn contextual_codes_require_a_successful_local_choice_and_keep_their_identity() {
        use crate::{ByteCursor, ByteReader, InspectByteReader, WireCodecError};

        crate::value_table! {
            First, "test.first", FIRST, "Table 1", [
                (Exact(1), Assigned, "First", "Defined in the first edition."),
            ]
        }
        crate::value_table! {
            Second, "test.second", FIRST, "Table 2", [
                (Exact(1), Reserved, "Reserved", "Reserved in the next edition."),
            ]
        }
        #[derive(WireSchema)]
        #[wire(spec = FIRST)]
        #[wire_transient(code, fallback_values = Second, contextual_values = First, doc = "Versioned code.")]
        #[wire_transient(version, contextual_values = First, doc = "Format version.")]
        struct Message;
        let f = Message::F;
        let raw = f.code.unresolved();
        assert!(std::ptr::eq(raw.descriptor(), Message::SCHEMA.items[0]));
        assert_eq!(
            raw.descriptor().semantics.domain,
            Some(ValueDomain::Contextual)
        );
        assert_eq!(
            raw.descriptor().semantics.contextual_values,
            &[First::TABLE, Second::TABLE]
        );
        assert_eq!(f.version.when(false), f.version.unresolved());
        assert!(
            raw.descriptor()
                .resolve(Some(&SyntaxValue::UInt(1)))
                .value
                .is_none()
        );
        let input = bytes::Bytes::from_static(&[1, 1, 1, 1, 1]);
        let mut plain = ByteReader::new(input.clone());
        plain
            .select_fields(|c| c.u8(raw), |_| panic!("selection on a plain reader"))
            .unwrap();
        assert_eq!(plain.remaining(), 4);
        let mut c = InspectByteReader::new_root(Message::SCHEMA.root, input);
        c.try_map_u8(raw, |_| Ok::<_, WireCodecError>(Tag::Video))
            .unwrap();
        c.try_map_u8(f.code.when(true), |_| Ok::<_, WireCodecError>(Tag::Video))
            .unwrap();
        const SECOND: &[(FieldSpec, FieldSpec)] = &[Message::F.code.binding_when(false)];
        c.select_fields(|c| c.u8(raw), |_| SECOND).unwrap();
        c.select_fields(|c| c.u8(raw), |_| &[]).unwrap();
        let result = c.select_fields(
            |c| {
                c.u8(raw)?;
                c.u8(f.version.unresolved())
            },
            |_| panic!("missing discriminator"),
        );
        let report = c.finish_exact(result);
        assert!(report.parsed.is_err());
        for (i, label) in [None, Some("First"), Some("Reserved"), None, None]
            .into_iter()
            .enumerate()
        {
            let node = &report.tree.nodes[i + 1];
            assert_eq!(node.desc.key, raw.descriptor().key);
            assert_eq!(node.desc.owner, raw.descriptor().owner);
            assert_eq!(node.span.byte_range(), i..i + 1);
            assert_eq!(node.value, SyntaxValue::UInt(1));
            assert_eq!(node.value_info().map(|info| info.label), label);
            assert_eq!(node.meaning.as_deref(), label);
        }
        assert_eq!(
            report.tree.nodes[3].value_info().unwrap().status,
            ValueStatus::Reserved
        );
    }

    #[test]
    fn generated_fields_keep_their_domains_without_parsing_a_sample() {
        macro_rules! schema {
            ($binding:ident) => {
                #[derive(WireSchema)]
                #[wire(spec = FIRST)]
                #[wire_transient(lookup, domain = $binding, values = Tag, doc = "Binding with defaults.")]
                #[wire_transient(kind, domain = Code, values = Tag, doc = "Record type code.")]
                #[cfg_attr(all(), wire_transient(channel, domain = Negotiated, doc = "Session channel."))]
                #[wire_transient(count, quantity = PayloadBytes, doc = "Payload byte count.")]
                #[wire_opaque(bytes, doc = "Uninterpreted payload.")]
                #[wire_computed(extra, domain = Numeric, doc = "Derived length.")]
                #[wire_computed(diagnostic, local, doc = "Diagnostic for this record.")]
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
        assert_eq!(
            Entry::F.kind.descriptor().semantics.values,
            Some(Tag::TABLE)
        );
        let channel = Entry::F.channel.descriptor().semantics;
        assert_eq!(channel.domain, Some(ValueDomain::Negotiated));
        assert!(channel.values.is_none());
        assert_eq!(
            Entry::F.count.descriptor().semantics.domain,
            Some(ValueDomain::Numeric)
        );
        assert_eq!(
            Entry::F.bytes.descriptor().semantics.domain,
            Some(ValueDomain::Opaque)
        );
        assert_eq!(
            Entry::F.extra.descriptor().semantics.domain,
            Some(ValueDomain::Numeric)
        );
        assert_eq!(Entry::F.diagnostic.descriptor().semantics.domain, None);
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
    fn ascii_matching_sorts_by_folded_bytes_and_returns_the_declared_key() {
        #[derive(InspectLabel)]
        #[inspect(table = "test.transport", ascii_case_insensitive)]
        enum Transport {
            #[inspect(value = "UDP")]
            Udp,
            #[inspect(value = "tcp")]
            Tcp,
        }
        let table = Transport::TABLE;
        assert_eq!(table.entries()[0].key, ValueKey::Text("tcp"));
        assert_eq!(table.lookup_text("TcP"), Transport::Tcp.value_info());
        assert_eq!(table.lookup_text("udp"), Transport::Udp.value_info());
        assert_eq!(table.lookup_text("uDp").unwrap().key, ValueKey::Text("UDP"));
        for unknown in ["", "ud", "udp2", " udp", "udp ", "ＵDP"] {
            assert!(table.lookup_text(unknown).is_none());
        }
        assert!(table.lookup(0).is_none());

        crate::value_table! {
            Names, "test.names.folded", FIRST, None, ascii_case_insensitive, [
                (Text("Z"), Assigned, "Last", "Last item."),
                (Text("a1"), Assigned, "Long", "A longer name."),
                (Text("A"), Assigned, "Short", "A prefix."),
            ]
        }
        for (entry, spelling) in Names::TABLE.entries().iter().zip(["a", "A1", "z"]) {
            assert_eq!(Names::TABLE.lookup_text(spelling), Some(entry));
        }
    }

    #[test]
    #[should_panic(expected = "duplicate or unsorted text key")]
    fn ascii_matching_rejects_case_collisions() {
        static ROWS: [ValueInfo; 2] = [
            ValueInfo {
                key: ValueKey::Text("TCP"),
                label: "TCP",
                status: ValueStatus::Assigned,
                summary: None,
                refs: &[],
            },
            ValueInfo {
                key: ValueKey::Text("tcp"),
                label: "Other",
                status: ValueStatus::Assigned,
                summary: None,
                refs: &[],
            },
        ];
        let literal = ValueTable::new("test.literal", &[], &ROWS);
        assert_eq!(literal.lookup_text("TCP"), Some(&ROWS[0]));
        assert_eq!(literal.lookup_text("tcp"), Some(&ROWS[1]));
        ValueTable::new_ascii_case_insensitive("test.duplicate", &[], &ROWS);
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
        #[wire_transient(code, domain = Identifier, spec = NEXT, syntax = "3", doc = "Versioned identifier.")]
        #[wire_transient(extension, domain = Bytes, direct_only, spec = NEXT, syntax = "4", doc = "Second-edition extension.")]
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
