//! Single-source ISO/IEC 23009-1 MPEG-DASH MPD XML cursor parser backed by `wire_codec::TextCursor`.

use wire_codec::{FieldSpec, InspectLabel, TextCursor, TextInspect};

use crate::{
    errors::{DashFormatError, DashFormatResult},
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, SegmentTimelineEntry, ServiceDescription, UtcTiming, is_valid_xml_char,
    },
};

/// Maximum allowed total XML element nesting depth across known MPD elements and skipped extensions.
pub const MAX_XML_DEPTH: usize = 64;

#[derive(Clone, Copy)]
struct XmlAttr<'a> {
    name: &'a str,
    value: &'a str,
}

#[derive(Clone, Copy)]
struct StartTag<'a> {
    full_tag_slice: &'a str,
    name: &'a str,
    attrs_slice: &'a str,
    self_closing: bool,
}

#[derive(Clone, Copy)]
struct XmlScanner<'a> {
    rem: &'a str,
    comment_idx: u32,
    depth: usize,
}

impl<'a> XmlScanner<'a> {
    fn new(input: &'a str) -> Self {
        let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
        Self {
            rem: stripped,
            comment_idx: 0,
            depth: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.rem.trim_start().is_empty()
    }

    fn skip_ws(&mut self) {
        self.rem = self.rem.trim_start();
    }

    fn skip_prolog_and_comments<C: TextCursor<'a>>(&mut self, c: &mut C) -> DashFormatResult<()> {
        loop {
            self.skip_ws();
            if self.rem.starts_with("<?") {
                let Some(end) = self.rem.find("?>") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML processing instruction".to_owned(),
                    ));
                };
                let pi = &self.rem[..end + 2];
                c.record_str(Mpd::F.xml_decl, pi);
                self.rem = &self.rem[end + 2..];
                continue;
            }
            if self.rem.starts_with("<!--") {
                let Some(end) = self.rem.find("-->") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML comment".to_owned(),
                    ));
                };
                let comment = &self.rem[..end + 3];
                c.record_str_indexed(Mpd::F.comment, self.comment_idx, comment);
                self.comment_idx += 1;
                self.rem = &self.rem[end + 3..];
                continue;
            }
            break;
        }
        Ok(())
    }

    fn peek_is_closing_tag(&mut self, c: &mut impl TextCursor<'a>) -> DashFormatResult<bool> {
        self.skip_prolog_and_comments(c)?;
        Ok(self.rem.starts_with("</"))
    }

    fn read_closing_tag(
        &mut self,
        c: &mut impl TextCursor<'a>,
        expected: &str,
    ) -> DashFormatResult<&'a str> {
        self.skip_prolog_and_comments(c)?;
        let Some(rest) = self.rem.strip_prefix("</") else {
            return Err(DashFormatError::InvalidXml(format!(
                "expected closing tag `</{expected}>`"
            )));
        };
        let Some(gt) = rest.find('>') else {
            return Err(DashFormatError::InvalidXml(format!(
                "unterminated closing tag `</{expected}>`"
            )));
        };
        if !self.rem.chars().next().is_none_or(is_valid_xml_char) {
            return Err(DashFormatError::InvalidXml(
                "illegal XML 1.0 control character".to_owned(),
            ));
        }
        let found = rest[..gt].trim();
        if !is_valid_xml_name(found) {
            return Err(DashFormatError::InvalidXml(format!(
                "invalid XML closing tag name `{found}`"
            )));
        }
        let full = &self.rem[..2 + gt + 1];
        self.rem = &rest[gt + 1..];
        if local_name(found) != local_name(expected) {
            return Err(DashFormatError::MismatchedClosingTag {
                expected: expected.to_owned(),
                found: found.to_owned(),
            });
        }
        self.depth = self.depth.saturating_sub(1);
        Ok(full)
    }

    fn read_start_tag<C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        diag_field: FieldSpec,
    ) -> DashFormatResult<Option<StartTag<'a>>> {
        self.skip_prolog_and_comments(c)?;
        if self.rem.is_empty() || self.rem.starts_with("</") {
            return Ok(None);
        }
        if !self.rem.starts_with('<') {
            return Err(DashFormatError::InvalidXml(format!(
                "expected `<` near `{}`",
                snippet(self.rem)
            )));
        }
        if self.rem.starts_with("<!") {
            return Err(DashFormatError::InvalidXml(format!(
                "unexpected XML declaration near `{}`",
                snippet(self.rem)
            )));
        }

        let after_lt = &self.rem[1..];
        let tag_end = find_tag_close(after_lt)?;
        let inside = &after_lt[..tag_end];
        let full_tag_slice = &self.rem[..1 + tag_end + 1];

        let (self_closing, body) = match inside.strip_suffix('/') {
            Some(b) => (true, b),
            None => (false, inside),
        };
        let trimmed = body.trim();
        if trimmed.is_empty() {
            return Err(DashFormatError::InvalidXml("empty XML tag name".to_owned()));
        }
        let name_len = trimmed
            .find(|ch: char| ch.is_ascii_whitespace())
            .unwrap_or(trimmed.len());
        let name = &trimmed[..name_len];
        if !is_valid_xml_name(name) {
            return Err(DashFormatError::InvalidXml(format!(
                "invalid XML element name `{name}`"
            )));
        }
        if self.depth >= MAX_XML_DEPTH {
            c.try_map_str::<(), _, _>(diag_field, full_tag_slice, |_| {
                Err(DashFormatError::NestingTooDeep { max: MAX_XML_DEPTH })
            })?;
            unreachable!()
        }
        self.rem = &after_lt[tag_end + 1..];
        if !self_closing {
            self.depth += 1;
        }
        let attrs_slice = trimmed[name_len..].trim();

        Ok(Some(StartTag {
            full_tag_slice,
            name,
            attrs_slice,
            self_closing,
        }))
    }

    fn read_text_until_close<C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        tag_name: &str,
    ) -> DashFormatResult<(&'a str, String)> {
        let start_rem = self.rem;
        let mut out = String::new();
        loop {
            let Some(lt) = self.rem.find('<') else {
                return Err(DashFormatError::InvalidXml(format!(
                    "expected text and `</{tag_name}>`"
                )));
            };
            if lt > 0 {
                let unescaped = unescape_xml(&self.rem[..lt])?;
                out.push_str(&unescaped);
                self.rem = &self.rem[lt..];
            }
            if self.rem.starts_with("</") {
                let consumed = start_rem.len() - self.rem.len();
                let raw_span = start_rem[..consumed].trim();
                self.read_closing_tag(c, tag_name)?;
                return Ok((raw_span, out.trim().to_owned()));
            }
            if let Some(after_cdata) = self.rem.strip_prefix("<![CDATA[") {
                let Some(end) = after_cdata.find("]]>") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated CDATA section".to_owned(),
                    ));
                };
                let cdata = &after_cdata[..end];
                if !cdata.chars().all(is_valid_xml_char) {
                    return Err(DashFormatError::InvalidXml(
                        "illegal XML 1.0 character inside CDATA".to_owned(),
                    ));
                }
                out.push_str(cdata);
                self.rem = &after_cdata[end + 3..];
                continue;
            }
            if self.rem.starts_with("<!--") {
                let Some(end) = self.rem[4..].find("-->") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML comment".to_owned(),
                    ));
                };
                let comment = &self.rem[..4 + end + 3];
                c.record_str_indexed(Mpd::F.comment, self.comment_idx, comment);
                self.comment_idx += 1;
                self.rem = &self.rem[4 + end + 3..];
                continue;
            }
            if self.rem.starts_with("<?") {
                let Some(end) = self.rem[2..].find("?>") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML processing instruction".to_owned(),
                    ));
                };
                self.rem = &self.rem[2 + end + 2..];
                continue;
            }
            return Err(DashFormatError::InvalidXml(format!(
                "unexpected child element inside `<{tag_name}>`"
            )));
        }
    }

    fn skip_unknown_element<C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        tag: StartTag<'a>,
        diag_field: FieldSpec,
    ) -> DashFormatResult<()> {
        let _ = parse_attrs(tag.attrs_slice)?;
        if tag.self_closing {
            return Ok(());
        }
        let mut open_stack: Vec<&'a str> = Vec::with_capacity(8);
        open_stack.push(tag.name);

        while let Some(&current_name) = open_stack.last() {
            let Some(lt) = self.rem.find('<') else {
                return Err(DashFormatError::InvalidXml(format!(
                    "unexpected EOF inside `<{current_name}>`"
                )));
            };
            if lt > 0 {
                let _ = unescape_xml(&self.rem[..lt])?;
                self.rem = &self.rem[lt..];
            }
            if self.rem.starts_with("</") {
                self.read_closing_tag(c, current_name)?;
                open_stack.pop();
                continue;
            }
            if let Some(after_cdata) = self.rem.strip_prefix("<![CDATA[") {
                let Some(end) = after_cdata.find("]]>") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated CDATA section".to_owned(),
                    ));
                };
                if !after_cdata[..end].chars().all(is_valid_xml_char) {
                    return Err(DashFormatError::InvalidXml(
                        "illegal XML 1.0 character inside CDATA".to_owned(),
                    ));
                }
                self.rem = &after_cdata[end + 3..];
                continue;
            }
            if self.rem.starts_with("<!--") {
                let Some(end) = self.rem[4..].find("-->") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML comment".to_owned(),
                    ));
                };
                self.rem = &self.rem[4 + end + 3..];
                continue;
            }
            if self.rem.starts_with("<?") {
                let Some(end) = self.rem[2..].find("?>") else {
                    return Err(DashFormatError::InvalidXml(
                        "unterminated XML processing instruction".to_owned(),
                    ));
                };
                self.rem = &self.rem[2 + end + 2..];
                continue;
            }
            let Some(child) = self.read_start_tag(c, diag_field)? else {
                return Err(DashFormatError::InvalidXml(format!(
                    "unexpected EOF inside `<{current_name}>`"
                )));
            };
            let _ = parse_attrs(child.attrs_slice)?;
            if !child.self_closing {
                open_stack.push(child.name);
            }
        }
        Ok(())
    }

    /// Compute the enclosing `&'a str` span of a non-self-closing element for `InspectTextReader`.
    /// When `C::TRACING` is `false`, returns `tag.full_tag_slice` with zero scanning overhead.
    fn traced_element_span<C: TextCursor<'a>>(&self, c: &C, tag: StartTag<'a>) -> &'a str {
        if !C::TRACING || tag.self_closing {
            return tag.full_tag_slice;
        }
        let Some(close_end_in_rem) = find_matching_close_end(self.rem, tag.name, self.depth) else {
            return tag.full_tag_slice;
        };
        let Some(start) = c.byte_offset_of(tag.full_tag_slice) else {
            return tag.full_tag_slice;
        };
        let Some(rem_start) = c.byte_offset_of(self.rem) else {
            return tag.full_tag_slice;
        };
        let root = c.root_str();
        let total = tag.full_tag_slice.len().saturating_add(close_end_in_rem);
        let end = start.saturating_add(total);
        if start.saturating_add(tag.full_tag_slice.len()) == rem_start
            && end <= root.len()
            && root.is_char_boundary(start)
            && root.is_char_boundary(end)
        {
            &root[start..end]
        } else {
            tag.full_tag_slice
        }
    }
}

fn find_matching_close_end(
    orig_rem: &str,
    expected_tag: &str,
    current_depth: usize,
) -> Option<usize> {
    let mut stack: Vec<&str> = vec![local_name(expected_tag)];
    let mut offset = 0usize;

    while offset < orig_rem.len() {
        let rem = &orig_rem[offset..];
        let lt = rem.find('<')?;
        offset += lt;
        let rem = &orig_rem[offset..];
        if let Some(after_comment) = rem.strip_prefix("<!--") {
            let end = after_comment.find("-->")?;
            offset += 4 + end + 3;
            continue;
        }
        if let Some(after_cdata) = rem.strip_prefix("<![CDATA[") {
            let end = after_cdata.find("]]>")?;
            offset += 9 + end + 3;
            continue;
        }
        if let Some(after_pi) = rem.strip_prefix("<?") {
            let end = after_pi.find("?>")?;
            offset += 2 + end + 2;
            continue;
        }
        if let Some(after_close) = rem.strip_prefix("</") {
            let gt = after_close.find('>')?;
            let found = local_name(after_close[..gt].trim());
            offset += 2 + gt + 1;
            let expected = stack.pop()?;
            if found != expected {
                return None;
            }
            if stack.is_empty() {
                return Some(offset);
            }
            continue;
        }
        if rem.starts_with("<!") {
            return None;
        }
        if current_depth.saturating_add(stack.len()) > MAX_XML_DEPTH {
            return None;
        }
        let after_lt = &rem[1..];
        let tag_end = find_tag_close(after_lt).ok()?;
        let inside = &after_lt[..tag_end];
        let self_closing = inside.ends_with('/');
        let name = inside
            .trim_end_matches('/')
            .trim()
            .split(|ch: char| ch.is_ascii_whitespace())
            .next()
            .unwrap_or("");
        if name.is_empty() {
            return None;
        }
        offset += 1 + tag_end + 1;
        if !self_closing {
            stack.push(local_name(name));
        }
    }
    None
}

fn find_tag_close(s: &str) -> DashFormatResult<usize> {
    let mut quote: Option<u8> = None;
    for (i, b) in s.bytes().enumerate() {
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Ok(i),
                b'<' => {
                    return Err(DashFormatError::InvalidXml(
                        "unexpected `<` inside XML start tag".to_owned(),
                    ));
                }
                _ => {}
            },
        }
    }
    Err(DashFormatError::InvalidXml(
        "unterminated XML tag (missing `>` or unclosed quote)".to_owned(),
    ))
}

fn local_name(raw: &str) -> &str {
    match raw.rsplit_once(':') {
        Some((_, local)) => local,
        None => raw,
    }
}

fn snippet(s: &str) -> &str {
    let trimmed = s.trim_start();
    match trimmed.char_indices().nth(24) {
        Some((idx, _)) => &trimmed[..idx],
        None => trimmed,
    }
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

fn parse_attrs<'a>(mut s: &'a str) -> DashFormatResult<Vec<XmlAttr<'a>>> {
    let mut attrs: Vec<XmlAttr<'a>> = Vec::new();
    loop {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        let Some(eq) = s.find('=') else {
            return Err(DashFormatError::InvalidAttribute {
                name: s.to_owned(),
                detail: "expected XML attribute NAME=\"VALUE\"".to_owned(),
            });
        };
        let name = s[..eq].trim();
        if name.is_empty() {
            return Err(DashFormatError::InvalidXml(
                "empty XML attribute name".to_owned(),
            ));
        }
        if !is_valid_xml_name(name) {
            return Err(DashFormatError::InvalidAttribute {
                name: name.to_owned(),
                detail: "invalid XML attribute name".to_owned(),
            });
        }
        if attrs.iter().any(|existing| existing.name == name) {
            return Err(DashFormatError::InvalidAttribute {
                name: name.to_owned(),
                detail: format!("duplicate XML attribute `{name}`"),
            });
        }
        let after_eq = s[eq + 1..].trim_start();
        let quote = match after_eq.as_bytes().first().copied() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => {
                return Err(DashFormatError::InvalidAttribute {
                    name: name.to_owned(),
                    detail: "expected quoted XML attribute value".to_owned(),
                });
            }
        };
        let rest = &after_eq[1..];
        let Some(end_q) = rest.find(quote) else {
            return Err(DashFormatError::InvalidAttribute {
                name: name.to_owned(),
                detail: "unterminated XML attribute quote".to_owned(),
            });
        };
        let value = &rest[..end_q];
        if value.contains('<') {
            return Err(DashFormatError::InvalidXml(format!(
                "unescaped `<` in XML attribute `{name}`"
            )));
        }
        let _ = unescape_xml(value)?;
        attrs.push(XmlAttr { name, value });
        let after_val = &rest[end_q + 1..];
        if !after_val.is_empty() && !after_val.starts_with(|ch: char| ch.is_ascii_whitespace()) {
            return Err(DashFormatError::InvalidXml(
                "missing whitespace between XML attributes".to_owned(),
            ));
        }
        s = after_val;
    }
    Ok(attrs)
}

fn unescape_xml(raw: &str) -> DashFormatResult<String> {
    if !raw.chars().all(is_valid_xml_char) {
        return Err(DashFormatError::InvalidXml(
            "illegal XML 1.0 control character".to_owned(),
        ));
    }
    if !raw.contains('&') {
        return Ok(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            return Err(DashFormatError::InvalidXml(format!(
                "unclosed XML entity reference in `{raw}`"
            )));
        };
        let ent = &after[..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                let decoded_char = if let Some(hex) = ent.strip_prefix("#x") {
                    (!hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
                        .then(|| u32::from_str_radix(hex, 16).ok())
                        .flatten()
                        .and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    (!dec.is_empty() && dec.bytes().all(|b| b.is_ascii_digit()))
                        .then(|| dec.parse::<u32>().ok())
                        .flatten()
                        .and_then(char::from_u32)
                } else {
                    return Err(DashFormatError::InvalidXml(format!(
                        "unknown XML entity reference `&{ent};`"
                    )));
                };
                let Some(ch) = decoded_char.filter(|&c| is_valid_xml_char(c)) else {
                    return Err(DashFormatError::InvalidXml(format!(
                        "invalid XML character reference `&{ent};`"
                    )));
                };
                out.push(ch);
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Parse an MPEG-DASH / LL-DASH XML MPD on the zero-overhead production path (`PlainTextReader`).
pub fn parse_mpd(input: &str) -> DashFormatResult<Mpd> {
    <Mpd as TextInspect>::parse_text(input)
}

/// Single normative cursor-based MPD XML parser shared by production parsing
/// (`PlainTextReader`) and byte-accurate `SyntaxTree` inspection (`InspectTextReader`).
pub fn decode_mpd_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> DashFormatResult<Mpd> {
    let initial_rem = c.remaining_str();
    let mut xml = XmlScanner::new(initial_rem);
    let result = decode_mpd_inner(c, &mut xml);
    let consumed = initial_rem.len().saturating_sub(xml.rem.len());
    let _ = c.take_bytes(consumed);
    result
}

fn decode_mpd_inner<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
) -> DashFormatResult<Mpd> {
    let Some(root_tag) = xml.read_start_tag(c, Mpd::F.unknown_element)? else {
        return Err(DashFormatError::MissingRootMpd);
    };
    if local_name(root_tag.name) != "MPD" {
        c.try_map_str::<(), _, _>(Mpd::F.mpd_type, root_tag.name, |_| {
            Err(DashFormatError::UnexpectedTag {
                expected: "MPD",
                found: root_tag.name.to_owned(),
            })
        })?;
        unreachable!()
    }

    let mut mpd_type = None;
    let mut profiles = None;
    let mut min_buffer_time = None;
    let mut media_presentation_duration = None;
    let mut availability_start_time = None;
    let mut publish_time = None;
    let mut minimum_update_period = None;
    let mut time_shift_buffer_depth = None;
    let mut suggested_presentation_delay = None;
    let mut unknown_attr_idx = 0u32;

    for attr in parse_attrs(root_tag.attrs_slice)? {
        match attr.name {
            "xmlns" => {}
            _ if attr.name.starts_with("xmlns:") => {}
            "type" => {
                mpd_type = Some(c.try_map_str(Mpd::F.mpd_type, attr.value, MpdType::parse)?)
            }
            "profiles" => {
                profiles = Some(record_unescaped_str(c, Mpd::F.profiles, attr.value)?);
            }
            "minBufferTime" => {
                min_buffer_time = Some(c.scope_str(Mpd::F.min_buffer_time, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            "mediaPresentationDuration" => {
                media_presentation_duration = Some(c.scope_str(
                    Mpd::F.media_presentation_duration,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            "availabilityStartTime" => {
                availability_start_time = Some(record_unescaped_str(
                    c,
                    Mpd::F.availability_start_time,
                    attr.value,
                )?);
            }
            "publishTime" => {
                publish_time = Some(record_unescaped_str(c, Mpd::F.publish_time, attr.value)?);
            }
            "minimumUpdatePeriod" => {
                minimum_update_period =
                    Some(c.scope_str(Mpd::F.minimum_update_period, attr.value, |sc| {
                        IsoDuration::decode_from_cursor(sc, attr.value)
                    })?);
            }
            "timeShiftBufferDepth" => {
                time_shift_buffer_depth = Some(c.scope_str(
                    Mpd::F.time_shift_buffer_depth,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            "suggestedPresentationDelay" => {
                suggested_presentation_delay = Some(c.scope_str(
                    Mpd::F.suggested_presentation_delay,
                    attr.value,
                    |sc| IsoDuration::decode_from_cursor(sc, attr.value),
                )?);
            }
            _ => {
                c.record_str_indexed(Mpd::F.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    let mut base_url = None;
    let mut service_descriptions = Vec::new();
    let mut utc_timings = Vec::new();
    let mut periods = Vec::new();
    let mut sd_idx = 0u32;
    let mut utc_idx = 0u32;
    let mut period_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    if !root_tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, root_tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, Mpd::F.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF before </MPD>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            match local_name(child.name) {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, Mpd::F.base_url)?);
                }
                "ServiceDescription" => {
                    let sd = c.scope_str_indexed(
                        Mpd::F.service_description,
                        sd_idx,
                        child_span,
                        |sc| decode_service_description_cursor(sc, xml, child),
                    )?;
                    sd_idx += 1;
                    service_descriptions.push(sd);
                }
                "UTCTiming" => {
                    let utc =
                        c.scope_str_indexed(Mpd::F.utc_timing, utc_idx, child_span, |sc| {
                            decode_utc_timing_cursor(sc, xml, child)
                        })?;
                    utc_idx += 1;
                    utc_timings.push(utc);
                }
                "Period" => {
                    let period =
                        c.scope_str_indexed(Mpd::F.period, period_idx, child_span, |sc| {
                            decode_period_cursor(sc, xml, child)
                        })?;
                    period_idx += 1;
                    periods.push(period);
                }
                _ => {
                    xml.skip_unknown_element(c, child, Mpd::F.unknown_element)?;
                    c.record_str_indexed(Mpd::F.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    xml.skip_prolog_and_comments(c)?;
    if !xml.is_empty() {
        return Err(DashFormatError::InvalidXml(format!(
            "unexpected trailing content after </MPD>: `{}`",
            snippet(xml.rem)
        )));
    }
    debug_assert_eq!(xml.depth, 0);

    Ok(Mpd {
        mpd_type: mpd_type.unwrap_or(MpdType::Static),
        profiles: profiles.ok_or(DashFormatError::MissingAttribute {
            element: "MPD",
            name: "profiles",
        })?,
        min_buffer_time: min_buffer_time.ok_or(DashFormatError::MissingAttribute {
            element: "MPD",
            name: "minBufferTime",
        })?,
        media_presentation_duration,
        availability_start_time,
        publish_time,
        minimum_update_period,
        time_shift_buffer_depth,
        suggested_presentation_delay,
        base_url,
        service_descriptions,
        utc_timings,
        periods,
    })
}

fn decode_service_description_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<ServiceDescription> {
    let f = &ServiceDescription::F;
    let mut id = None;
    let mut latency = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, f.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <ServiceDescription>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            if local_name(child.name) == "Latency" {
                latency = Some(c.scope_str(f.latency, child_span, |sc| {
                    decode_latency_cursor(sc, xml, child)
                })?);
            } else {
                xml.skip_unknown_element(c, child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(ServiceDescription { id, latency })
}

fn decode_latency_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Latency> {
    let f = &Latency::F;
    let mut lat = Latency::default();
    let mut unknown_attr_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "target" => {
                lat.target_ms = Some(parse_u64_cursor(c, f.target_ms, attr.value, "target")?)
            }
            "min" => lat.min_ms = Some(parse_u64_cursor(c, f.min_ms, attr.value, "min")?),
            "max" => lat.max_ms = Some(parse_u64_cursor(c, f.max_ms, attr.value, "max")?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip_unknown_element(c, tag, ServiceDescription::F.unknown_element)?;
    Ok(lat)
}

fn decode_utc_timing_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<UtcTiming> {
    let f = &UtcTiming::F;
    let mut scheme_id_uri = None;
    let mut value = None;
    let mut unknown_attr_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "schemeIdUri" => {
                scheme_id_uri = Some(record_unescaped_str(c, f.scheme_id_uri, attr.value)?);
            }
            "value" => value = Some(record_unescaped_str(c, f.value, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip_unknown_element(c, tag, Mpd::F.unknown_element)?;
    Ok(UtcTiming {
        scheme_id_uri: scheme_id_uri.ok_or(DashFormatError::MissingAttribute {
            element: "UTCTiming",
            name: "schemeIdUri",
        })?,
        value,
    })
}

fn decode_period_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Period> {
    let f = &Period::F;
    let mut id = None;
    let mut start = None;
    let mut duration = None;
    let mut base_url = None;
    let mut adaptation_sets = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut aset_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            "start" => {
                start = Some(c.scope_str(f.start, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            "duration" => {
                duration = Some(c.scope_str(f.duration, attr.value, |sc| {
                    IsoDuration::decode_from_cursor(sc, attr.value)
                })?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, f.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <Period>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            match local_name(child.name) {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "AdaptationSet" => {
                    let aset =
                        c.scope_str_indexed(f.adaptation_sets, aset_idx, child_span, |sc| {
                            decode_adaptation_set_cursor(sc, xml, child)
                        })?;
                    aset_idx += 1;
                    adaptation_sets.push(aset);
                }
                _ => {
                    xml.skip_unknown_element(c, child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(Period {
        id,
        start,
        duration,
        base_url,
        adaptation_sets,
    })
}

fn decode_adaptation_set_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<AdaptationSet> {
    let f = &AdaptationSet::F;
    let mut id = None;
    let mut content_type = None;
    let mut mime_type = None;
    let mut codecs = None;
    let mut segment_alignment = None;
    let mut start_with_sap = None;
    let mut lang = None;
    let mut base_url = None;
    let mut segment_template = None;
    let mut representations = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut rep_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "id" => id = Some(parse_u32_cursor(c, f.id, attr.value, "AdaptationSet id")?),
            "contentType" => {
                content_type = Some(c.try_map_str(f.content_type, attr.value, |s| {
                    Ok::<_, DashFormatError>(ContentType::parse(&unescape_xml(s)?))
                })?);
            }
            "mimeType" => mime_type = Some(record_unescaped_str(c, f.mime_type, attr.value)?),
            "codecs" => codecs = Some(record_unescaped_str(c, f.codecs, attr.value)?),
            "segmentAlignment" => {
                segment_alignment = Some(parse_bool_cursor(
                    c,
                    f.segment_alignment,
                    attr.value,
                    "segmentAlignment",
                )?);
            }
            "startWithSAP" => {
                start_with_sap = Some(parse_u8_cursor(
                    c,
                    f.start_with_sap,
                    attr.value,
                    "startWithSAP",
                )?);
            }
            "lang" => lang = Some(record_unescaped_str(c, f.lang, attr.value)?),
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, f.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <AdaptationSet>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            match local_name(child.name) {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "SegmentTemplate" => {
                    segment_template = Some(c.scope_str(f.segment_template, child_span, |sc| {
                        decode_segment_template_cursor(sc, xml, child)
                    })?);
                }
                "Representation" => {
                    let rep =
                        c.scope_str_indexed(f.representations, rep_idx, child_span, |sc| {
                            decode_representation_cursor(sc, xml, child)
                        })?;
                    rep_idx += 1;
                    representations.push(rep);
                }
                _ => {
                    xml.skip_unknown_element(c, child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(AdaptationSet {
        id,
        content_type,
        mime_type,
        codecs,
        segment_alignment,
        start_with_sap,
        lang,
        base_url,
        segment_template,
        representations,
    })
}

fn decode_representation_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<Representation> {
    let f = &Representation::F;
    let mut id = None;
    let mut bandwidth = None;
    let mut codecs = None;
    let mut mime_type = None;
    let mut width = None;
    let mut height = None;
    let mut frame_rate = None;
    let mut audio_sampling_rate = None;
    let mut base_url = None;
    let mut segment_template = None;
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "id" => id = Some(record_unescaped_str(c, f.id, attr.value)?),
            "bandwidth" => {
                bandwidth = Some(parse_u64_cursor(c, f.bandwidth, attr.value, "bandwidth")?);
            }
            "codecs" => codecs = Some(record_unescaped_str(c, f.codecs, attr.value)?),
            "mimeType" => mime_type = Some(record_unescaped_str(c, f.mime_type, attr.value)?),
            "width" => width = Some(parse_u32_cursor(c, f.width, attr.value, "width")?),
            "height" => height = Some(parse_u32_cursor(c, f.height, attr.value, "height")?),
            "frameRate" => frame_rate = Some(record_unescaped_str(c, f.frame_rate, attr.value)?),
            "audioSamplingRate" => {
                audio_sampling_rate = Some(parse_audio_sampling_rate_cursor(
                    c,
                    f.audio_sampling_rate,
                    attr.value,
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, f.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <Representation>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            match local_name(child.name) {
                "BaseURL" => {
                    base_url = Some(read_base_url_cursor(c, xml, child, f.base_url)?);
                }
                "SegmentTemplate" => {
                    segment_template = Some(c.scope_str(f.segment_template, child_span, |sc| {
                        decode_segment_template_cursor(sc, xml, child)
                    })?);
                }
                _ => {
                    xml.skip_unknown_element(c, child, f.unknown_element)?;
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                }
            }
        }
    }

    Ok(Representation {
        id: id.ok_or(DashFormatError::MissingAttribute {
            element: "Representation",
            name: "id",
        })?,
        bandwidth: bandwidth.ok_or(DashFormatError::MissingAttribute {
            element: "Representation",
            name: "bandwidth",
        })?,
        codecs,
        mime_type,
        width,
        height,
        frame_rate,
        audio_sampling_rate,
        base_url,
        segment_template,
    })
}

fn decode_segment_template_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentTemplate> {
    let f = &SegmentTemplate::F;
    let mut timescale = 1u64;
    let mut duration = None;
    let mut start_number = 1u64;
    let mut initialization = None;
    let mut media = None;
    let mut presentation_time_offset = None;
    let mut availability_time_offset = None;
    let mut availability_time_complete = None;
    let mut timeline = Vec::new();
    let mut unknown_attr_idx = 0u32;
    let mut unknown_elem_idx = 0u32;
    let mut s_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "timescale" => {
                timescale = c.try_map_uint_str(f.timescale, attr.value, |s| {
                    let v = s
                        .parse::<u64>()
                        .map_err(|e| DashFormatError::InvalidNumber {
                            context: "timescale",
                            detail: e.to_string(),
                        })?;
                    if v == 0 {
                        return Err(DashFormatError::InvalidNumber {
                            context: "timescale",
                            detail: "SegmentTemplate timescale must be > 0".to_owned(),
                        });
                    }
                    Ok((v, v))
                })?;
            }
            "duration" => duration = Some(parse_u64_cursor(c, f.duration, attr.value, "duration")?),
            "startNumber" => {
                start_number = parse_u64_cursor(c, f.start_number, attr.value, "startNumber")?;
            }
            "initialization" => {
                initialization = Some(record_unescaped_str(c, f.initialization, attr.value)?);
            }
            "media" => media = Some(record_unescaped_str(c, f.media, attr.value)?),
            "presentationTimeOffset" => {
                presentation_time_offset = Some(parse_u64_cursor(
                    c,
                    f.presentation_time_offset,
                    attr.value,
                    "presentationTimeOffset",
                )?);
            }
            "availabilityTimeOffset" => {
                availability_time_offset = Some(parse_f64_cursor(
                    c,
                    f.availability_time_offset,
                    attr.value,
                    "availabilityTimeOffset",
                )?);
            }
            "availabilityTimeComplete" => {
                availability_time_complete = Some(parse_bool_cursor(
                    c,
                    f.availability_time_complete,
                    attr.value,
                    "availabilityTimeComplete",
                )?);
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    if !tag.self_closing {
        loop {
            if xml.peek_is_closing_tag(c)? {
                xml.read_closing_tag(c, tag.name)?;
                break;
            }
            let Some(child) = xml.read_start_tag(c, f.unknown_element)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <SegmentTemplate>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span(c, child);
            if local_name(child.name) == "SegmentTimeline" {
                if !child.self_closing {
                    loop {
                        if xml.peek_is_closing_tag(c)? {
                            xml.read_closing_tag(c, child.name)?;
                            break;
                        }
                        let Some(s_tag) = xml.read_start_tag(c, f.unknown_element)? else {
                            return Err(DashFormatError::InvalidXml(
                                "unexpected EOF inside <SegmentTimeline>".to_owned(),
                            ));
                        };
                        let s_span = xml.traced_element_span(c, s_tag);
                        if local_name(s_tag.name) == "S" {
                            let entry =
                                c.scope_str_indexed(f.timeline_entry, s_idx, s_span, |sc| {
                                    decode_timeline_entry_cursor(sc, xml, s_tag)
                                })?;
                            s_idx += 1;
                            timeline.push(entry);
                        } else {
                            xml.skip_unknown_element(c, s_tag, f.unknown_element)?;
                            c.record_str_indexed(f.unknown_element, unknown_elem_idx, s_span);
                            unknown_elem_idx += 1;
                        }
                    }
                }
            } else {
                xml.skip_unknown_element(c, child, f.unknown_element)?;
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
            }
        }
    }

    Ok(SegmentTemplate {
        timescale,
        duration,
        start_number,
        initialization,
        media,
        presentation_time_offset,
        availability_time_offset,
        availability_time_complete,
        timeline,
    })
}

fn decode_timeline_entry_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    tag: StartTag<'a>,
) -> DashFormatResult<SegmentTimelineEntry> {
    let f = &SegmentTimelineEntry::F;
    let mut t = None;
    let mut d = None;
    let mut r = None;
    let mut unknown_attr_idx = 0u32;

    for attr in parse_attrs(tag.attrs_slice)? {
        match attr.name {
            "t" => t = Some(parse_u64_cursor(c, f.t, attr.value, "S@t")?),
            "d" => d = Some(parse_u64_cursor(c, f.d, attr.value, "S@d")?),
            "r" => {
                r = Some(
                    c.parse_int_str(f.r, attr.value, |e: std::num::ParseIntError| {
                        DashFormatError::InvalidNumber {
                            context: "S@r",
                            detail: e.to_string(),
                        }
                    })?,
                );
            }
            _ => {
                c.record_str_indexed(f.unknown_attribute, unknown_attr_idx, attr.value);
                unknown_attr_idx += 1;
            }
        }
    }

    xml.skip_unknown_element(c, tag, SegmentTemplate::F.unknown_element)?;
    Ok(SegmentTimelineEntry {
        t,
        d: d.ok_or(DashFormatError::MissingAttribute {
            element: "S",
            name: "d",
        })?,
        r,
    })
}

struct TextLabel(String);
impl InspectLabel for TextLabel {}

fn read_base_url_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    xml: &mut XmlScanner<'a>,
    child: StartTag<'a>,
    field: FieldSpec,
) -> DashFormatResult<String> {
    if child.self_closing {
        let TextLabel(s) = c.try_map_str(field, child.full_tag_slice, |_| {
            Ok::<_, DashFormatError>(TextLabel(String::new()))
        })?;
        Ok(s)
    } else {
        let (raw_span, decoded) = xml.read_text_until_close(c, child.name)?;
        let span = if raw_span.is_empty() {
            child.full_tag_slice
        } else {
            raw_span
        };
        let TextLabel(s) = c.try_map_str(field, span, |_| {
            Ok::<_, DashFormatError>(TextLabel(decoded))
        })?;
        Ok(s)
    }
}

fn record_unescaped_str<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> DashFormatResult<String> {
    let TextLabel(s) = c.try_map_str(field, raw, |slice| {
        Ok::<_, DashFormatError>(TextLabel(unescape_xml(slice)?))
    })?;
    Ok(s)
}

fn parse_audio_sampling_rate_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> DashFormatResult<u32> {
    c.try_map_uint_str(field, raw, |s| {
        let unescaped = unescape_xml(s)?;
        let tokens: Vec<&str> = unescaped.split_ascii_whitespace().collect();
        if tokens.is_empty() || tokens.len() > 2 {
            return Err(DashFormatError::InvalidNumber {
                context: "audioSamplingRate",
                detail: format!("expected 1 or 2 positive sample rates, got `{s}`"),
            });
        }
        let mut max_rate = 0u32;
        for tok in tokens {
            let rate = tok
                .parse::<u32>()
                .map_err(|e| DashFormatError::InvalidNumber {
                    context: "audioSamplingRate",
                    detail: e.to_string(),
                })?;
            if rate == 0 {
                return Err(DashFormatError::InvalidNumber {
                    context: "audioSamplingRate",
                    detail: "audioSamplingRate must be > 0".to_owned(),
                });
            }
            max_rate = max_rate.max(rate);
        }
        Ok((u64::from(max_rate), max_rate))
    })
}

fn parse_u8_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u8> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u32_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u32> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_u64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<u64> {
    c.parse_uint_str(field, raw, |e: std::num::ParseIntError| {
        DashFormatError::InvalidNumber {
            context,
            detail: e.to_string(),
        }
    })
}

fn parse_f64_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    context: &'static str,
) -> DashFormatResult<f64> {
    c.try_map_float_str(field, raw, |s| {
        let val = s
            .parse::<f64>()
            .map_err(|e| DashFormatError::InvalidNumber {
                context,
                detail: e.to_string(),
            })?;
        if !val.is_finite() || val < 0.0 {
            return Err(DashFormatError::InvalidNumber {
                context,
                detail: format!("non-finite or negative float `{s}`"),
            });
        }
        Ok((val, val))
    })
}

fn parse_bool_cursor<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
    name: &str,
) -> DashFormatResult<bool> {
    c.try_map_str(field, raw, |s| match s.trim() {
        "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        other => Err(DashFormatError::InvalidAttribute {
            name: name.to_owned(),
            detail: format!("expected boolean `true`/`false`, got `{other}`"),
        }),
    })
}
