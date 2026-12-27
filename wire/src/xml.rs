//! Bounded UTF-8 XML events over a borrowed input. quick-xml owns tokenization and
//! matching names. Wire owns source ranges, validation budgets and inspect scopes.
//! DTDs and custom entity expansion are deliberately unsupported.

use std::{borrow::Cow, collections::HashSet, fmt};

use quick_xml::{
    NsReader, XmlVersion,
    errors::IllFormedError,
    events::{BytesStart, Event},
    name::{NamespaceResolver, QName, ResolveResult},
};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

use crate::{FieldSpec, ScopeTarget, TextCursor, WireCodecError, subslice_byte_range};

#[with_context]
#[derive(Debug, Error)]
pub enum XmlError {
    #[error("XML nesting exceeds the limit of {max}")]
    NestingTooDeep { max: usize },
    #[context]
    #[error("mismatched XML closing tag")]
    MismatchedClosingTag,
    #[context]
    #[error("invalid XML token")]
    Read,
    #[context]
    #[error("invalid XML start tag")]
    StartTag,
    #[context(from = quick_xml::events::attributes::AttrError)]
    #[error("malformed XML attribute")]
    Attribute,
    #[context(from = quick_xml::escape::EscapeError)]
    #[error("invalid XML escape")]
    Escape,
    #[error("invalid XML cursor")]
    Cursor(#[from] WireCodecError),
    #[error("invalid XML: {0}")]
    Invalid(&'static str),
}

impl Diagnostic for XmlError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::NestingTooDeep { max } => reason!("xml.nesting_too_deep", max),
            Self::MismatchedClosingTag(_) => reason!("xml.mismatched_closing_tag"),
            Self::Read(_) => reason!("xml.read"),
            Self::StartTag(_) => reason!("xml.start_tag"),
            Self::Attribute(_) => reason!("xml.attribute"),
            Self::Escape(_) => reason!("xml.escape"),
            Self::Cursor(ref err) => return err.diagnostic(),
            Self::Invalid(_) => reason!("xml.invalid"),
        })
    }
}

type Result<T> = std::result::Result<T, XmlError>;

fn invalid(detail: &'static str) -> XmlError {
    XmlError::Invalid(detail)
}

pub struct Attribute<'a> {
    pub name: &'a str,
    /// Exact unquoted slice in the original document, including entity references.
    pub raw: &'a str,
    /// XML 1.0 normalized value. Borrowed when no normalization is needed.
    pub value: Cow<'a, str>,
}

pub struct StartTag<'a> {
    pub name: &'a str,
    pub full_tag_slice: &'a str,
    pub attrs: Vec<Attribute<'a>>,
    pub self_closing: bool,
}

impl<'a> StartTag<'a> {
    pub fn local_name(&self) -> &'a str {
        self.name.rsplit(':').next().unwrap_or(self.name)
    }
}

pub fn unescape(raw: &str) -> Result<Cow<'_, str>> {
    let text = quick_xml::escape::unescape(raw)?;
    if !text.chars().all(is_valid_xml_char) {
        return Err(invalid("illegal XML 1.0 character"));
    }
    Ok(text)
}

pub fn write_escaped(out: &mut impl fmt::Write, text: &str) -> fmt::Result {
    out.write_str(&escaped(text)?)
}

fn escaped(text: &str) -> std::result::Result<Cow<'_, str>, fmt::Error> {
    if !text.chars().all(is_valid_xml_char) {
        return Err(fmt::Error);
    }
    Ok(quick_xml::escape::escape(text))
}

/// Literal tabs and line breaks in attributes become spaces under XML 1.0
/// §3.3.3. Character references preserve the original code points.
pub fn write_escaped_attribute(out: &mut impl fmt::Write, text: &str) -> fmt::Result {
    let escaped = escaped(text)?;
    let mut start = 0;
    for (pos, whitespace) in escaped.match_indices(['\t', '\n', '\r']) {
        out.write_str(&escaped[start..pos])?;
        write!(out, "&#x{:X};", whitespace.as_bytes()[0])?;
        start = pos + 1;
    }
    out.write_str(&escaped[start..])
}

pub const fn is_valid_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
    )
}

fn is_xml_name_start_char(ch: char) -> bool {
    matches!(
        ch,
        ':' | 'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

fn is_xml_name_char(ch: char) -> bool {
    is_xml_name_start_char(ch)
        || matches!(
            ch,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
        )
}

fn is_valid_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first == ':' || name.ends_with(':') {
        return false;
    }
    is_xml_name_start_char(first) && chars.all(is_xml_name_char)
}

// quick-xml borrows from the slice reader, but the attribute iterator's lifetime is
// tied to BytesStart. Recover only checked subslices of the original UTF-8 input.
fn source_slice<'a>(raw: &'a str, bytes: &[u8]) -> Result<&'a str> {
    subslice_byte_range(raw.as_bytes(), bytes)
        .and_then(|range| raw.get(range))
        .ok_or_else(|| invalid("token outside its source range"))
}

fn start_tag<'a>(
    event: BytesStart<'_>,
    raw: &'a str,
    self_closing: bool,
    resolver: &NamespaceResolver,
) -> Result<StartTag<'a>> {
    let name = source_slice(raw, event.name().as_ref())?;
    if !is_valid_xml_name(name) {
        return Err(invalid("invalid element name"));
    }
    // NsReader has already installed declarations from this very tag. Check
    // the prefix before committing the event, including in skipped subtrees.
    if let Some(prefix) = event.name().prefix()
        && matches!(
            resolver.resolve_prefix(Some(prefix), true),
            ResolveResult::Unknown(_)
        )
    {
        return Err(invalid("unbound element prefix"));
    }
    let mut attrs = Vec::new();
    let mut seen = HashSet::new();
    // Check uniqueness with a set rather than comparing every attribute pair.
    for item in event.attributes().with_checks(false) {
        let attr = item?;
        let range = subslice_byte_range(raw.as_bytes(), attr.key.as_ref())
            .ok_or_else(|| invalid("attribute outside its source range"))?;
        let pos = range.start;
        let name = raw
            .get(range)
            .ok_or_else(|| invalid("invalid attribute name"))?;
        if pos == 0 || !matches!(raw.as_bytes()[pos - 1], b' ' | b'\t' | b'\r' | b'\n') {
            return Err(invalid("missing whitespace before attribute"));
        }
        if !is_valid_xml_name(name) || !seen.insert(name) {
            return Err(invalid("invalid or duplicate attribute name"));
        }
        let value = source_slice(raw, attr.value.as_ref())?;
        if value.contains('<') {
            return Err(invalid("unescaped '<' in attribute"));
        }
        let normalized = match attr.normalized_value(XmlVersion::Implicit1_0) {
            Ok(Cow::Borrowed(_)) => Cow::Borrowed(value),
            Ok(Cow::Owned(text)) => {
                if !text.chars().all(is_valid_xml_char) {
                    return Err(invalid("illegal XML 1.0 character"));
                }
                Cow::Owned(text)
            }
            Err(quick_xml::Error::Escape(e)) => return Err(e.into()),
            Err(e) => return Err(e).at(XmlError::Read),
        };
        attrs.push(Attribute {
            name,
            raw: value,
            value: normalized,
        });
    }
    Ok(StartTag {
        name,
        full_tag_slice: raw,
        attrs,
        self_closing,
    })
}

enum Token<'a> {
    Start(StartTag<'a>),
    End,
    Text(Cow<'a, str>),
    Eof,
}

fn xml_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\r' | '\n')
}

pub struct XmlReader<'a> {
    reader: NsReader<&'a [u8]>,
    input: &'a str,
    position: usize,
    depth: usize,
    max_depth: usize,
    declaration: FieldSpec,
    comment: FieldSpec,
    comment_idx: u32,
}

impl<'a> XmlReader<'a> {
    pub fn new(
        input: &'a str,
        max_depth: usize,
        declaration: FieldSpec,
        comment: FieldSpec,
    ) -> Self {
        let input = input.strip_prefix('\u{feff}').unwrap_or(input);
        let mut reader = NsReader::from_str(input);
        reader.config_mut().enable_all_checks(true);
        Self {
            reader,
            input,
            position: 0,
            depth: 0,
            max_depth,
            declaration,
            comment,
            comment_idx: 0,
        }
    }

    /// The failing token remains unconsumed on both the plain and inspect paths.
    /// Token errors are terminal. Recreate the reader to parse a different document.
    pub fn remaining(&self) -> &'a str {
        &self.input[self.position..]
    }

    /// Commit only after both the XML grammar and the caller's content model
    /// accept the token. Comments and processing instructions are transparent.
    fn next<T>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
        record_markup: bool,
        mut accept: impl FnMut(usize, Token<'a>) -> Result<Option<T>>,
    ) -> Result<T> {
        // quick-xml has already read a rejected event. Resuming from its next
        // event would pair that event with the rejected token's source range.
        if self.reader.buffer_position() as usize != self.position {
            return Err(invalid("cannot resume after a rejected XML token"));
        }
        // quick-xml would strip another BOM without including its bytes in
        // buffer_position(). The optional document BOM was handled in new().
        if self.position == 0 && self.input.starts_with('\u{feff}') {
            let bom = &self.input[..'\u{feff}'.len_utf8()];
            c.try_map_str::<(), _, _>(field, bom, |_| Err(invalid("duplicate UTF-8 BOM")))?;
            unreachable!()
        }
        loop {
            let start = self.position;
            let event = self.reader.read_event();
            let end = self.reader.buffer_position() as usize;
            let raw = self
                .input
                .get(start..end)
                .ok_or_else(|| invalid("invalid token boundary"))?;
            let value =
                self.decode_event(c, event, raw, record_markup)
                    .and_then(|token| match token {
                        Some(token) => accept(start, token),
                        None => Ok(None),
                    });
            let value = match value {
                Ok(value) => value,
                Err(err) => {
                    c.try_map_redacted_str::<(), _>(field, raw, |_| Err(err))?;
                    unreachable!()
                }
            };
            self.position = end;
            if let Some(value) = value {
                return Ok(value);
            }
        }
    }

    fn decode_event(
        &mut self,
        c: &mut impl TextCursor<'a>,
        event: quick_xml::Result<Event<'a>>,
        raw: &'a str,
        record_markup: bool,
    ) -> Result<Option<Token<'a>>> {
        let token = || {
            frame!(
                "xml.read",
                byte_offset = c.byte_offset_of(raw).unwrap_or(self.position),
                depth = self.depth
            )
        };
        let event = match event {
            Err(error @ quick_xml::Error::IllFormed(IllFormedError::MismatchedEndTag { .. })) => {
                return Err(error).ctx(XmlError::MismatchedClosingTag, |_| {
                    token().with_reason(reason!("xml.mismatched_closing_tag"))
                });
            }
            other => other.ctx(XmlError::Read, |_| token().with_reason(reason!("xml.read")))?,
        };
        if !raw.chars().all(is_valid_xml_char) {
            return Err(invalid("illegal XML 1.0 character"));
        }
        let empty = matches!(event, Event::Empty(_));
        Ok(Some(match event {
            Event::Start(tag) | Event::Empty(tag) => {
                if self.depth >= self.max_depth {
                    return Err(XmlError::NestingTooDeep {
                        max: self.max_depth,
                    });
                }
                let tag = start_tag(tag, raw, empty, self.reader.resolver())
                    .ctx(XmlError::StartTag, |e| token().with_reason(e.diagnostic()))?;
                self.depth += usize::from(!empty);
                Token::Start(tag)
            }
            Event::End(_) => {
                self.depth = self
                    .depth
                    .checked_sub(1)
                    .ok_or_else(|| invalid("unmatched closing tag"))?;
                Token::End
            }
            Event::CData(_) | Event::GeneralRef(_) if self.depth == 0 => {
                return Err(invalid("character data outside the document element"));
            }
            Event::Text(_) if self.depth == 0 && !raw.chars().all(xml_space) => {
                return Err(invalid("text outside the document element"));
            }
            Event::Text(_) if raw.contains("]]>") => {
                return Err(invalid("CDATA terminator in text"));
            }
            Event::Text(_) => Token::Text(Cow::Borrowed(raw)),
            Event::CData(text) => Token::Text(Cow::Borrowed(source_slice(raw, &text)?)),
            Event::GeneralRef(_) => Token::Text(
                unescape(raw).ctx(XmlError::Read, |e| token().with_reason(e.diagnostic()))?,
            ),
            Event::Comment(_) => {
                if record_markup {
                    c.record_str_indexed(self.comment, self.comment_idx, raw);
                    self.comment_idx += 1;
                }
                return Ok(None);
            }
            Event::Decl(_) if self.position != 0 => {
                return Err(invalid("XML declaration must come first"));
            }
            Event::PI(_) | Event::Decl(_) => {
                if record_markup {
                    c.record_str(self.declaration, raw);
                }
                return Ok(None);
            }
            Event::DocType(_) => return Err(invalid("DOCTYPE is unsupported")),
            Event::Eof if self.depth != 0 => return Err(invalid("unexpected EOF inside element")),
            Event::Eof => Token::Eof,
        }))
    }

    /// Consume the next child start or the matching end of its parent.
    pub fn next_child(
        &mut self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> Result<Option<StartTag<'a>>> {
        self.next(c, field, true, |_, token| match token {
            Token::Start(tag) => Ok(Some(Some(tag))),
            Token::End | Token::Eof => Ok(Some(None)),
            Token::Text(s) if s.chars().all(xml_space) => Ok(None),
            Token::Text(_) => Err(invalid("unexpected character data between elements")),
        })
    }

    /// After the root element only XML whitespace, comments and processing
    /// instructions are allowed.
    pub fn finish(&mut self, c: &mut impl TextCursor<'a>, field: FieldSpec) -> Result<()> {
        self.next(c, field, true, |_, token| match token {
            Token::Eof => Ok(Some(())),
            Token::Text(s) if s.chars().all(xml_space) => Ok(None),
            _ => Err(invalid("unexpected content after the document element")),
        })
    }

    fn current_start(&self, tag: &StartTag<'_>) -> std::result::Result<usize, WireCodecError> {
        subslice_byte_range(self.input.as_bytes(), tag.full_tag_slice.as_bytes())
            .filter(|range| range.end == self.position && (tag.self_closing || self.depth > 0))
            .map(|range| range.start)
            .ok_or(WireCodecError::InvalidData(
                "expected the current XML start tag",
            ))
    }

    /// Resolve the current element while its own namespace declarations are in
    /// scope. An element without a prefix or a default binding has no namespace.
    pub fn element_namespace(&self, tag: &StartTag<'_>) -> Result<Option<Cow<'_, str>>> {
        self.current_start(tag)?;
        match self
            .reader
            .resolver()
            .resolve_element(QName(tag.name.as_bytes()))
            .0
        {
            ResolveResult::Unbound => Ok(None),
            ResolveResult::Bound(ns) => {
                let raw = std::str::from_utf8(ns.into_inner())
                    .map_err(|_| invalid("invalid namespace encoding"))?;
                unescape(raw).map(Some)
            }
            ResolveResult::Unknown(_) => Err(invalid("unbound element prefix")),
        }
    }

    /// Unknown extensions use the same token, depth, and attribute checks as known elements.
    pub fn skip(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
    ) -> Result<&'a str> {
        self.skip_contents(c, tag, field, true)
    }

    fn skip_contents(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
        record_markup: bool,
    ) -> Result<&'a str> {
        let start = self.current_start(tag)?;
        if !tag.self_closing {
            let depth = self.depth;
            while self.depth >= depth {
                self.next(c, field, record_markup, |_, _| Ok(Some(())))?;
            }
        }
        Ok(&self.input[start..self.position])
    }

    pub fn text(
        &mut self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> Result<(&'a str, String)> {
        self.text_contents(c, field, true)
    }

    fn text_contents(
        &mut self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
        record_markup: bool,
    ) -> Result<(&'a str, String)> {
        let start = self.position;
        let mut value = String::new();
        let end = self.next(c, field, record_markup, |offset, token| match token {
            Token::Text(text) => {
                value.push_str(&text);
                Ok(None)
            }
            Token::End => Ok(Some(offset)),
            Token::Start(_) | Token::Eof => Err(invalid("expected text and a closing tag")),
        })?;
        Ok((
            self.input[start..end].trim_matches(xml_space),
            value.trim_matches(xml_space).to_owned(),
        ))
    }

    /// Process just the children of this start tag. An empty element has
    /// no matching End event, so asking for its first child would read a sibling.
    pub fn children<C, E>(
        &mut self,
        c: &mut C,
        tag: &StartTag<'a>,
        field: FieldSpec,
        mut decode: impl FnMut(&mut C, &mut Self, StartTag<'a>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E>
    where
        C: TextCursor<'a>,
        E: From<XmlError>,
    {
        self.current_start(tag).diagnose(XmlError::StartTag)?;
        if tag.self_closing {
            return Ok(());
        }
        let level = self.depth;
        while let Some(child) = self.next_child(c, field)? {
            decode(c, self, child)?;
            if self.depth != level {
                return Err(invalid("child parser did not end at its parent").into());
            }
        }
        Ok(())
    }

    /// Read one scalar for a typed conversion. The raw span is the original
    /// UTF-8 content, including entity spellings. A self-closing element has
    /// a zero-width value at the end of its tag.
    pub fn scalar(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
    ) -> Result<(&'a str, String)> {
        self.current_start(tag)?;
        if tag.self_closing {
            return Ok((&self.input[self.position..self.position], String::new()));
        }
        self.text_contents(c, field, false)
    }

    /// Bind a public scalar value to its exact source spelling.
    pub fn text_field(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
    ) -> Result<String> {
        let (raw, value) = self.scalar(c, tag, field)?;
        c.record_str(field, raw);
        Ok(value)
    }

    /// Retain the original extent of a sensitive scalar without a text preview.
    pub fn redacted_field(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
    ) -> Result<String> {
        let (raw, value) = self.scalar(c, tag, field)?;
        c.try_map_redacted_str(field, raw, |_| Ok(value))
    }

    /// Validate the whole extension and record a single bounded scope. Do
    /// not copy the opaque contents or duplicate trivia in the parent.
    pub fn extension(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: StartTag<'a>,
        field: FieldSpec,
    ) -> Result<()> {
        self.element(c, field, None, tag, |c, xml, tag| {
            xml.skip_contents(c, &tag, field, false).map(drop)
        })
    }

    /// The end of the element is known only after decoding its children. Record it
    /// from the real stream position without scanning the subtree a second time.
    pub fn element<C, T, E>(
        &mut self,
        c: &mut C,
        field: impl ScopeTarget,
        index: Option<u32>,
        tag: StartTag<'a>,
        decode: impl FnOnce(&mut C, &mut Self, StartTag<'a>) -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E>
    where
        C: TextCursor<'a>,
        E: fmt::Display + From<WireCodecError>,
    {
        let start = self.current_start(&tag)?;
        c.scope_prefix(field, index, &self.input[start..], |child| {
            let result = decode(child, self, tag);
            child.take_bytes(self.position - start)?;
            result
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PlainTextReader, WireSchema};

    #[derive(WireSchema)]
    #[wire(local, doc = "XML cursor test input.")]
    #[wire_transient(token, local, doc = "Original XML token.")]
    struct XmlTest {}

    #[test]
    fn skipped_elements_use_the_original_ranges_and_cannot_be_consumed_twice() {
        let input = "<root><x a='&amp;'><x/></x><end/></root>";
        let field = XmlTest::F.token;
        let mut xml = XmlReader::new(input, 3, field, field);
        let mut cursor = PlainTextReader::new(input);
        let _root = xml.next_child(&mut cursor, field).unwrap().unwrap();
        let child = xml.next_child(&mut cursor, field).unwrap().unwrap();
        assert_eq!(child.attrs[0].raw, "&amp;");
        assert_eq!(child.attrs[0].value, "&");
        assert_eq!(
            xml.skip(&mut cursor, &child, field).unwrap(),
            "<x a='&amp;'><x/></x>"
        );
        assert!(xml.skip(&mut cursor, &child, field).is_err());
        assert_eq!(xml.remaining(), "<end/></root>");
    }

    #[test]
    fn attribute_normalization_keeps_references_distinct_from_literal_whitespace() {
        let raw = "左\t\r\n\r\n中&#x9;&#xD;&#xA;&amp;右";
        let input = format!("<root a='{raw}'/>");
        let field = XmlTest::F.token;
        let mut xml = XmlReader::new(&input, 1, field, field);
        let mut cursor = PlainTextReader::new(&input);
        let root = xml.next_child(&mut cursor, field).unwrap().unwrap();
        assert_eq!(root.attrs[0].raw, raw);
        assert_eq!(root.attrs[0].value, "左   中\t\r\n&右");
        let mut attribute = String::new();
        write_escaped_attribute(&mut attribute, &root.attrs[0].value).unwrap();
        assert_eq!(attribute, "左   中&#x9;&#xD;&#xA;&amp;右");
        assert!(write_escaped_attribute(&mut attribute, "ok\t\u{1}").is_err());
        assert_eq!(attribute, "左   中&#x9;&#xD;&#xA;&amp;右");
        let mut text = String::new();
        write_escaped(&mut text, &root.attrs[0].value).unwrap();
        assert_eq!(text, "左   中\t\r\n&amp;右");
    }

    #[test]
    fn element_namespace_follows_the_current_tag_and_nested_rebindings() {
        let input = r#"<root xmlns="urn:a&amp;b" xmlns:p="urn:outer"><p:x xmlns:p="urn:inner"><x xmlns=""/></p:x><p:x/><x/><unbound:x/></root>"#;
        let field = XmlTest::F.token;
        let mut xml = XmlReader::new(input, 3, field, field);
        let mut cursor = PlainTextReader::new(input);
        let root = xml.next_child(&mut cursor, field).unwrap().unwrap();
        assert_eq!(
            xml.element_namespace(&root).unwrap().as_deref(),
            Some("urn:a&b")
        );
        let nested = xml.next_child(&mut cursor, field).unwrap().unwrap();
        assert_eq!(
            xml.element_namespace(&nested).unwrap().as_deref(),
            Some("urn:inner")
        );
        assert!(xml.element_namespace(&root).is_err());
        let unqualified = xml.next_child(&mut cursor, field).unwrap().unwrap();
        assert_eq!(xml.element_namespace(&unqualified).unwrap(), None);
        assert!(xml.next_child(&mut cursor, field).unwrap().is_none());
        for expected in ["urn:outer", "urn:a&b"] {
            let child = xml.next_child(&mut cursor, field).unwrap().unwrap();
            assert_eq!(
                xml.element_namespace(&child).unwrap().as_deref(),
                Some(expected)
            );
        }
        let Err(err) = xml.next_child(&mut cursor, field) else {
            panic!("unbound prefix must fail before committing the tag");
        };
        assert_eq!(xml.remaining(), "<unbound:x/></root>");
        let report = yams_diagnostics::DiagnosticReport::capture(&err);
        assert!(report.to_string().contains(&format!(
            "byte_offset={}",
            input.find("<unbound:x/>").unwrap()
        )));
    }

    #[test]
    fn malformed_xml_keeps_typed_causes_and_never_echoes_document_tokens() {
        use yams_diagnostics::{DiagnosticReport, find_source};

        let field = XmlTest::F.token;
        for (token, code) in [
            ("</PRIVATE>", "xml.mismatched_closing_tag"),
            ("<child a='&PRIVATE;'/>", "xml.escape"),
            ("<child a=PRIVATE/>", "xml.attribute"),
        ] {
            let prefix = "\u{feff}<root><!-- \u{2603}\u{2606} -->";
            let input = format!("{prefix}{token}");
            let mut xml = XmlReader::new(&input, 3, field, field);
            let mut cursor = PlainTextReader::new(&input);
            xml.next_child(&mut cursor, field).unwrap().unwrap();
            let Err(error) = xml.next_child(&mut cursor, field) else {
                panic!("accepted {token}")
            };
            assert_eq!(xml.remaining(), token);
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), code);
            assert!(
                report
                    .to_string()
                    .contains(&format!("byte_offset={}", prefix.len()))
            );
            assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
            match code {
                "xml.escape" => {
                    assert!(find_source::<quick_xml::escape::EscapeError>(&error).is_some())
                }
                "xml.attribute" => assert!(
                    find_source::<quick_xml::events::attributes::AttrError>(&error).is_some()
                ),
                _ => assert!(matches!(
                    find_source::<quick_xml::Error>(&error),
                    Some(quick_xml::Error::IllFormed(
                        IllFormedError::MismatchedEndTag { .. }
                    ))
                )),
            }
        }
    }

    #[test]
    fn rejected_child_does_not_let_a_subsequent_read_skip_ahead() {
        let input = "<root>text<next/></root>";
        let field = XmlTest::F.token;
        let mut xml = XmlReader::new(input, 3, field, field);
        let mut cursor = PlainTextReader::new(input);
        xml.next_child(&mut cursor, field).unwrap().unwrap();
        for _ in 0..2 {
            assert!(xml.next_child(&mut cursor, field).is_err());
            assert_eq!(xml.remaining(), "text<next/></root>");
        }
    }

    #[test]
    fn rejects_misplaced_declarations_and_character_data_outside_the_root() {
        for input in [
            " <?xml version='1.0'?><x/>",
            "&#32;<x/>",
            "<![CDATA[ ]]><x/>",
        ] {
            let field = XmlTest::F.token;
            let mut xml = XmlReader::new(input, 3, field, field);
            let mut cursor = PlainTextReader::new(input);
            assert!(xml.next_child(&mut cursor, field).is_err(), "{input}");
        }
    }
}
