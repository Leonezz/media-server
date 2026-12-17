//! Bounded UTF-8 XML events over a borrowed input. quick-xml owns tokenization and
//! matching names. Wire owns source ranges, validation budgets and inspect scopes.
//! DTDs and custom entity expansion are deliberately unsupported.

use std::{borrow::Cow, collections::HashSet, fmt};

use quick_xml::{
    Reader,
    errors::IllFormedError,
    events::{BytesStart, Event},
};
use thiserror::Error;

use crate::{FieldSpec, ScopeTarget, TextCursor, WireCodecError, subslice_byte_range};

#[derive(Debug, Error)]
pub enum XmlError {
    #[error("XML nesting exceeds the limit of {max}")]
    NestingTooDeep { max: usize },
    #[error("expected </{expected}>, found </{found}>")]
    MismatchedClosingTag { expected: String, found: String },
    #[error("invalid XML: {0}")]
    Invalid(String),
}

type Result<T> = std::result::Result<T, XmlError>;

fn invalid(error: impl fmt::Display) -> XmlError {
    XmlError::Invalid(error.to_string())
}

pub struct Attribute<'a> {
    pub name: &'a str,
    /// Exact unquoted slice in the original document, including entity references.
    pub raw: &'a str,
    /// Value for semantic parsing. Borrowed when no references need expansion.
    pub value: Cow<'a, str>,
}

pub struct StartTag<'a> {
    pub name: &'a str,
    pub full_tag_slice: &'a str,
    pub attrs: Vec<Attribute<'a>>,
    pub self_closing: bool,
}

impl StartTag<'_> {
    pub fn local_name(&self) -> &str {
        self.name.rsplit(':').next().unwrap_or(self.name)
    }
}

pub fn unescape(raw: &str) -> Result<Cow<'_, str>> {
    let text = quick_xml::escape::unescape(raw).map_err(invalid)?;
    if !text.chars().all(is_valid_xml_char) {
        return Err(invalid("illegal XML 1.0 character"));
    }
    Ok(text)
}

pub fn write_escaped(out: &mut impl fmt::Write, text: &str) -> fmt::Result {
    if !text.chars().all(is_valid_xml_char) {
        return Err(fmt::Error);
    }
    out.write_str(&quick_xml::escape::escape(text))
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

fn start_tag<'a>(event: BytesStart<'_>, raw: &'a str, self_closing: bool) -> Result<StartTag<'a>> {
    let name = source_slice(raw, event.name().as_ref())?;
    if !is_valid_xml_name(name) {
        return Err(invalid("invalid element name"));
    }
    let mut attrs = Vec::new();
    let mut seen = HashSet::new();
    // Check uniqueness with a set rather than comparing every attribute pair.
    for item in event.attributes().with_checks(false) {
        let attr = item.map_err(invalid)?;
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
        attrs.push(Attribute {
            name,
            raw: value,
            value: unescape(value)?,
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
    reader: Reader<&'a [u8]>,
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
        let mut reader = Reader::from_str(input);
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
            let value = self
                .decode_event(c, event, raw)
                .and_then(|token| match token {
                    Some(token) => accept(start, token),
                    None => Ok(None),
                });
            let value = match value {
                Ok(value) => value,
                Err(err) => {
                    c.try_map_str::<(), _, _>(field, raw, |_| Err(err))?;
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
    ) -> Result<Option<Token<'a>>> {
        let event = event.map_err(|err| match err {
            quick_xml::Error::IllFormed(IllFormedError::MismatchedEndTag { expected, found }) => {
                XmlError::MismatchedClosingTag { expected, found }
            }
            other => invalid(other),
        })?;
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
                let tag = start_tag(tag, raw, empty)?;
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
            Event::GeneralRef(_) => Token::Text(unescape(raw)?),
            Event::Comment(_) => {
                c.record_str_indexed(self.comment, self.comment_idx, raw);
                self.comment_idx += 1;
                return Ok(None);
            }
            Event::Decl(_) if self.position != 0 => {
                return Err(invalid("XML declaration must come first"));
            }
            Event::PI(_) | Event::Decl(_) => {
                c.record_str(self.declaration, raw);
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
        self.next(c, field, |_, token| match token {
            Token::Start(tag) => Ok(Some(Some(tag))),
            Token::End | Token::Eof => Ok(Some(None)),
            Token::Text(s) if s.chars().all(xml_space) => Ok(None),
            Token::Text(_) => Err(invalid("unexpected character data between elements")),
        })
    }

    /// After the root element only XML whitespace, comments and processing
    /// instructions are allowed.
    pub fn finish(&mut self, c: &mut impl TextCursor<'a>, field: FieldSpec) -> Result<()> {
        self.next(c, field, |_, token| match token {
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

    /// Unknown extensions use the same token, depth, and attribute checks as known elements.
    pub fn skip(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag: &StartTag<'a>,
        field: FieldSpec,
    ) -> Result<&'a str> {
        let start = self.current_start(tag).map_err(invalid)?;
        if !tag.self_closing {
            let depth = self.depth;
            while self.depth >= depth {
                self.next(c, field, |_, _| Ok(Some(())))?;
            }
        }
        Ok(&self.input[start..self.position])
    }

    pub fn text(
        &mut self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
    ) -> Result<(&'a str, String)> {
        let start = self.position;
        let mut value = String::new();
        let end = self.next(c, field, |offset, token| match token {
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
    #[wire_transient(token)]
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
