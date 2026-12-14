//! Single-source ISO/IEC 23009-1 MPEG-DASH MPD XML cursor parser backed by `wire_codec::TextCursor`.

use wire_codec::{FieldSpec, InspectLabel, TextCursor, TextInspect};

use crate::{
    errors::{DashFormatError, DashFormatResult},
    mpd::Mpd,
    types::{
        AdaptationSet, ContentType, IsoDuration, Latency, MpdType, Period, Representation,
        SegmentTemplate, SegmentTimelineEntry, ServiceDescription, UtcTiming,
    },
};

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
}

impl<'a> XmlScanner<'a> {
    fn new(input: &'a str) -> Self {
        let stripped = input.strip_prefix('\u{feff}').unwrap_or(input);
        Self {
            rem: stripped,
            comment_idx: 0,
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
        let found = rest[..gt].trim();
        let full = &self.rem[..2 + gt + 1];
        self.rem = &rest[gt + 1..];
        if local_name(found) != local_name(expected) {
            return Err(DashFormatError::MismatchedClosingTag {
                expected: expected.to_owned(),
                found: found.to_owned(),
            });
        }
        Ok(full)
    }

    fn read_start_tag<C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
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

        let after_lt = &self.rem[1..];
        let tag_end = find_tag_close(after_lt)?;
        let inside = &after_lt[..tag_end];
        let full_tag_slice = &self.rem[..1 + tag_end + 1];
        self.rem = &after_lt[tag_end + 1..];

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
        let attrs_slice = trimmed[name_len..].trim();

        Ok(Some(StartTag {
            full_tag_slice,
            name,
            attrs_slice,
            self_closing,
        }))
    }

    fn read_text_until_close(
        &mut self,
        c: &mut impl TextCursor<'a>,
        tag_name: &str,
    ) -> DashFormatResult<&'a str> {
        let Some(lt) = self.rem.find('<') else {
            return Err(DashFormatError::InvalidXml(format!(
                "expected text and `</{tag_name}>`"
            )));
        };
        let text = self.rem[..lt].trim();
        self.rem = &self.rem[lt..];
        self.read_closing_tag(c, tag_name)?;
        Ok(text)
    }

    fn skip_unknown_element<C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        tag: StartTag<'a>,
    ) -> DashFormatResult<()> {
        if tag.self_closing {
            return Ok(());
        }
        loop {
            if self.peek_is_closing_tag(c)? {
                self.read_closing_tag(c, tag.name)?;
                return Ok(());
            }
            let Some(child) = self.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(format!(
                    "unexpected EOF inside `<{}>`",
                    tag.name
                )));
            };
            self.skip_unknown_element(c, child)?;
        }
    }

    /// Compute the enclosing `&'a str` span of a non-self-closing element for `InspectTextReader`.
    /// When `C::TRACING` is `false`, returns `tag.full_tag_slice` with zero scanning overhead.
    fn traced_element_span<C: TextCursor<'a>>(&self, tag: StartTag<'a>) -> &'a str {
        if !C::TRACING || tag.self_closing {
            return tag.full_tag_slice;
        }
        let Some(close_end_in_rem) = find_matching_close_end(self.rem, tag.name) else {
            return tag.full_tag_slice;
        };
        let total = tag.full_tag_slice.len() + close_end_in_rem;
        // Safety: `tag.full_tag_slice` is immediately contiguous before `self.rem`.
        let ptr_start = tag.full_tag_slice.as_ptr() as usize;
        let ptr_rem = self.rem.as_ptr() as usize;
        if ptr_start + tag.full_tag_slice.len() == ptr_rem {
            // SAFETY: both slices come from `c.root_str()` contiguously with UTF-8 boundaries.
            unsafe {
                std::str::from_utf8_unchecked(std::slice::from_raw_parts(
                    tag.full_tag_slice.as_ptr(),
                    total,
                ))
            }
        } else {
            tag.full_tag_slice
        }
    }
}

fn find_matching_close_end(mut rem: &str, expected_tag: &str) -> Option<usize> {
    let base_ptr = rem.as_ptr() as usize;
    let target = local_name(expected_tag);
    let mut depth = 1usize;

    while !rem.is_empty() {
        let lt = rem.find('<')?;
        rem = &rem[lt..];
        if rem.starts_with("<!--") {
            let end = rem.find("-->")?;
            rem = &rem[end + 3..];
            continue;
        }
        if rem.starts_with("<?") {
            let end = rem.find("?>")?;
            rem = &rem[end + 2..];
            continue;
        }
        if let Some(after_close) = rem.strip_prefix("</") {
            let gt = after_close.find('>')?;
            let found = local_name(after_close[..gt].trim());
            rem = &after_close[gt + 1..];
            if found == target {
                depth -= 1;
                if depth == 0 {
                    return Some((rem.as_ptr() as usize) - base_ptr);
                }
            } else if depth == 1 {
                return None;
            }
            continue;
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
        rem = &after_lt[tag_end + 1..];
        if !self_closing && local_name(name) == target {
            depth += 1;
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

fn parse_attrs<'a>(mut s: &'a str) -> DashFormatResult<Vec<XmlAttr<'a>>> {
    let mut attrs = Vec::new();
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
        attrs.push(XmlAttr { name, value });
        s = &rest[end_q + 1..];
    }
    Ok(attrs)
}

fn unescape_xml(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let ent = &after[..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                if let Some(hex) = ent.strip_prefix("#x")
                    && let Ok(code) = u32::from_str_radix(hex, 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else if let Some(dec) = ent.strip_prefix('#')
                    && let Ok(code) = dec.parse::<u32>()
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else {
                    out.push('&');
                    out.push_str(ent);
                    out.push(';');
                }
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// Parse an MPEG-DASH / LL-DASH XML MPD on the zero-overhead production path (`PlainTextReader`).
pub fn parse_mpd(input: &str) -> DashFormatResult<Mpd> {
    <Mpd as TextInspect>::parse_text(input)
}

/// Single normative cursor-based MPD XML parser shared by production parsing
/// (`PlainTextReader`) and byte-accurate `SyntaxTree` inspection (`InspectTextReader`).
pub fn decode_mpd_cursor<'a, C: TextCursor<'a>>(c: &mut C) -> DashFormatResult<Mpd> {
    let mut xml = XmlScanner::new(c.remaining_str());
    let Some(root_tag) = xml.read_start_tag(c)? else {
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF before </MPD>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            match local_name(child.name) {
                "BaseURL" => {
                    let text = if child.self_closing {
                        ""
                    } else {
                        xml.read_text_until_close(c, child.name)?
                    };
                    base_url = Some(record_unescaped_str(c, Mpd::F.base_url, text)?);
                }
                "ServiceDescription" => {
                    let sd = c.scope_str_indexed(
                        Mpd::F.service_description,
                        sd_idx,
                        child_span,
                        |sc| decode_service_description_cursor(sc, &mut xml, child),
                    )?;
                    sd_idx += 1;
                    service_descriptions.push(sd);
                }
                "UTCTiming" => {
                    let utc =
                        c.scope_str_indexed(Mpd::F.utc_timing, utc_idx, child_span, |sc| {
                            decode_utc_timing_cursor(sc, &mut xml, child)
                        })?;
                    utc_idx += 1;
                    utc_timings.push(utc);
                }
                "Period" => {
                    let period =
                        c.scope_str_indexed(Mpd::F.period, period_idx, child_span, |sc| {
                            decode_period_cursor(sc, &mut xml, child)
                        })?;
                    period_idx += 1;
                    periods.push(period);
                }
                _ => {
                    c.record_str_indexed(Mpd::F.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                    xml.skip_unknown_element(c, child)?;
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <ServiceDescription>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            if local_name(child.name) == "Latency" {
                latency = Some(c.scope_str(f.latency, child_span, |sc| {
                    decode_latency_cursor(sc, xml, child)
                })?);
            } else {
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
                xml.skip_unknown_element(c, child)?;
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

    xml.skip_unknown_element(c, tag)?;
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

    xml.skip_unknown_element(c, tag)?;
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <Period>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            match local_name(child.name) {
                "BaseURL" => {
                    let text = if child.self_closing {
                        ""
                    } else {
                        xml.read_text_until_close(c, child.name)?
                    };
                    base_url = Some(record_unescaped_str(c, f.base_url, text)?);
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
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                    xml.skip_unknown_element(c, child)?;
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
                    Ok::<_, DashFormatError>(ContentType::parse(&unescape_xml(s)))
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <AdaptationSet>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            match local_name(child.name) {
                "BaseURL" => {
                    let text = if child.self_closing {
                        ""
                    } else {
                        xml.read_text_until_close(c, child.name)?
                    };
                    base_url = Some(record_unescaped_str(c, f.base_url, text)?);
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
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                    xml.skip_unknown_element(c, child)?;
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
                audio_sampling_rate = Some(parse_u32_cursor(
                    c,
                    f.audio_sampling_rate,
                    attr.value,
                    "audioSamplingRate",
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <Representation>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            match local_name(child.name) {
                "BaseURL" => {
                    let text = if child.self_closing {
                        ""
                    } else {
                        xml.read_text_until_close(c, child.name)?
                    };
                    base_url = Some(record_unescaped_str(c, f.base_url, text)?);
                }
                "SegmentTemplate" => {
                    segment_template = Some(c.scope_str(f.segment_template, child_span, |sc| {
                        decode_segment_template_cursor(sc, xml, child)
                    })?);
                }
                _ => {
                    c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                    unknown_elem_idx += 1;
                    xml.skip_unknown_element(c, child)?;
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
            "timescale" => timescale = parse_u64_cursor(c, f.timescale, attr.value, "timescale")?,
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
            let Some(child) = xml.read_start_tag(c)? else {
                return Err(DashFormatError::InvalidXml(
                    "unexpected EOF inside <SegmentTemplate>".to_owned(),
                ));
            };
            let child_span = xml.traced_element_span::<C>(child);
            if local_name(child.name) == "SegmentTimeline" {
                if !child.self_closing {
                    loop {
                        if xml.peek_is_closing_tag(c)? {
                            xml.read_closing_tag(c, child.name)?;
                            break;
                        }
                        let Some(s_tag) = xml.read_start_tag(c)? else {
                            return Err(DashFormatError::InvalidXml(
                                "unexpected EOF inside <SegmentTimeline>".to_owned(),
                            ));
                        };
                        let s_span = xml.traced_element_span::<C>(s_tag);
                        if local_name(s_tag.name) == "S" {
                            let entry =
                                c.scope_str_indexed(f.timeline_entry, s_idx, s_span, |sc| {
                                    decode_timeline_entry_cursor(sc, xml, s_tag)
                                })?;
                            s_idx += 1;
                            timeline.push(entry);
                        } else {
                            c.record_str_indexed(f.unknown_element, unknown_elem_idx, s_span);
                            unknown_elem_idx += 1;
                            xml.skip_unknown_element(c, s_tag)?;
                        }
                    }
                }
            } else {
                c.record_str_indexed(f.unknown_element, unknown_elem_idx, child_span);
                unknown_elem_idx += 1;
                xml.skip_unknown_element(c, child)?;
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

    xml.skip_unknown_element(c, tag)?;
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

fn record_unescaped_str<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> DashFormatResult<String> {
    let TextLabel(s) = c.try_map_str(field, raw, |slice| {
        Ok::<_, DashFormatError>(TextLabel(unescape_xml(slice)))
    })?;
    Ok(s)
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
