//! Ordered HTTP Link fields. Both ICE advertisements and WHEP extension
//! lookups consume this grammar, including quoted separators and escapes.

use wire_codec::{StructSchema, TextCursor, TextInspect, WireCodecError, WireSchema};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="ice_link_header",spec=media_standards::RFC8288,syntax="3")]
#[wire_transient(comma, domain = Fixed, doc = "Comma separating link values.")]
#[wire_transient(padding, domain = Reserved, doc = "Optional surrounding whitespace.")]
#[wire_opaque(ignored, doc = "Invalid or empty link member ignored by the caller.")]
pub struct IceLinkHeader {
    /// Link values in field order.
    #[wire(domain = Structure)]
    pub links: Vec<Link>,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="link",spec=media_standards::RFC8288,syntax="3.1")]
#[wire_scope(target, doc = "Link target delimited by angle brackets.")]
#[wire_transient(open, domain = Fixed, doc = "Opening angle bracket.")]
#[wire_transient(close, domain = Fixed, doc = "Closing angle bracket.")]
#[wire_transient(semicolon, domain = Fixed, doc = "Semicolon introducing a target attribute.")]
#[wire_transient(padding, domain = Reserved, doc = "Optional surrounding whitespace.")]
#[wire_opaque(prefix, doc = "Unrecognized input before the link target.")]
pub struct Link {
    /// URI reference of the link target.
    #[wire(domain = Text)]
    pub uri: String,
    /// Target attributes in source order.
    #[wire(domain = Structure)]
    pub params: Vec<LinkParameter>,
}

// RFC 8288 allows extension attributes. RFC 9725 §4.6 defines the two
// authentication attributes used with the ice-server relation.
wire_codec::value_table! {
    LinkAttribute, "ice.link_attribute", media_standards::RFC8288, "3", ascii_case_insensitive,
    [
        (Text("anchor"), Assigned, "Anchor", "Overrides the link context."),
        (Text("credential"), Assigned, "Credential", "Long-term credential of a TURN server user."),
        (Text("hreflang"), Assigned, "Language", "Language hint for the target resource."),
        (Text("media"), Assigned, "Media", "Media to which the link applies."),
        (Text("rel"), Assigned, "Relation", "Relations from the link context to the target."),
        (Text("rev"), Deprecated, "Reverse relation", "Relations from the target to the link context."),
        (Text("title"), Assigned, "Title", "Human-readable title of the target."),
        (Text("title*"), Assigned, "Extended title", "Title with character encoding and optional language."),
        (Text("type"), Assigned, "Media type", "Media type hint for the target resource."),
        (Text("username"), Assigned, "User name", "User name for TURN authentication."),
    ]
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="link_parameter",spec=media_standards::RFC8288,syntax="3.4")]
#[wire_transient(padding, domain = Reserved, doc = "Optional surrounding whitespace.")]
#[wire_transient(equals, domain = Fixed, doc = "Equals sign before an attribute value.")]
pub struct LinkParameter {
    /// Attribute name.
    #[wire(values = LinkAttribute, reference(spec = media_standards::RFC9725, role = semantics, clause = "4.6"))]
    pub name: String,
    /// Token or quoted string interpreted according to the attribute name.
    #[wire(domain = Contextual)]
    pub value: String,
}

impl std::fmt::Debug for IceLinkHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceLinkHeader")
            .field("links", &self.links.len())
            .finish_non_exhaustive()
    }
}

impl Link {
    pub fn has_rel(&self, expected: &str) -> bool {
        self.params.iter().any(|p| {
            p.name.eq_ignore_ascii_case("rel")
                && p.value
                    .split_whitespace()
                    .any(|rel| rel.eq_ignore_ascii_case(expected))
        })
    }
}

impl TextInspect for IceLinkHeader {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let text = c.remaining_str();
        let mut links = Vec::new();
        for (i, (member, delimiter)) in split_quoted(text, b',').enumerate() {
            if !member.is_empty() {
                let parsed = c.scope_str_indexed(f.links, i as u32, member, |c| {
                    c.with_trimmed_str(f.padding, |c, segment| {
                        let Some((prefix, target)) = segment.split_once('<') else {
                            return ignored(c, segment);
                        };
                        let Some((uri, suffix)) = target.split_once('>') else {
                            return ignored(c, segment);
                        };
                        if uri.trim().is_empty() {
                            return ignored(c, segment);
                        }
                        if !prefix.is_empty() {
                            c.try_map_redacted_str(Link::F.prefix, prefix, |_| {
                                Ok::<_, WireCodecError>(())
                            })?;
                        }
                        c.record_str(Link::F.open, &segment[prefix.len()..prefix.len() + 1]);
                        let target = c.scope_str(Link::F.target, uri, |c| {
                            c.with_trimmed_str(Link::F.padding, |c, value| {
                                c.try_map_redacted_str(Link::F.uri, value, |s| {
                                    Ok::<_, WireCodecError>(s.to_owned())
                                })
                            })
                        })?;
                        c.record_str(
                            Link::F.close,
                            &segment[prefix.len() + 1 + uri.len()..prefix.len() + 2 + uri.len()],
                        );
                        let mut params = Vec::new();
                        for (i, (param, sep)) in split_quoted(suffix, b';').enumerate() {
                            if !param.trim().is_empty() {
                                if let Some(parameter) = c.scope_str_indexed(
                                    Link::F.params,
                                    params.len() as u32,
                                    param,
                                    decode_parameter,
                                )? {
                                    params.push(parameter);
                                }
                            } else if !param.is_empty() {
                                c.record_str_indexed(Link::F.padding, i as u32, param);
                            }
                            if let Some(sep) = sep {
                                c.record_str_indexed(Link::F.semicolon, i as u32, sep);
                            }
                        }
                        Ok(Some(Link {
                            uri: target,
                            params,
                        }))
                    })
                })?;
                if let Some(link) = parsed {
                    links.push(link);
                }
            }
            if let Some(sep) = delimiter {
                c.record_str_indexed(f.comma, i as u32, sep);
            }
        }
        c.take_bytes(text.len())?;
        Ok(Self { links })
    }
}

fn ignored<'a>(c: &mut impl TextCursor<'a>, raw: &'a str) -> Result<Option<Link>, WireCodecError> {
    c.try_map_redacted_str(IceLinkHeader::F.ignored, raw, |_| Ok(None))
}

fn decode_parameter<'a, C: TextCursor<'a>>(
    c: &mut C,
) -> Result<Option<LinkParameter>, WireCodecError> {
    let f = &LinkParameter::F;
    c.with_trimmed_str(f.padding, |c, param| {
        let (k, v) = param
            .split_once('=')
            .map_or((param, None), |(k, v)| (k, Some(v)));
        let name = k.trim_end();
        if name.is_empty() {
            return c.try_map_redacted_str(IceLinkHeader::F.ignored, param, |_| Ok(None));
        }
        c.record_str(f.name, name);
        if k.len() != name.len() {
            c.record_str_indexed(f.padding, 2, &k[name.len()..]);
        }
        let value = if let Some(raw) = v {
            c.record_str(f.equals, &param[k.len()..k.len() + 1]);
            let token = raw.trim_start();
            if token.len() != raw.len() {
                c.record_str_indexed(f.padding, 3, &raw[..raw.len() - token.len()]);
            }
            if name.eq_ignore_ascii_case("rel") || name.eq_ignore_ascii_case("credential-type") {
                c.try_map_str(f.value, token, |s| Ok::<_, WireCodecError>(unquote(s)))?
            } else {
                c.try_map_redacted_str(f.value, token, |s| Ok::<_, WireCodecError>(unquote(s)))?
            }
        } else {
            String::new()
        };
        Ok(Some(LinkParameter {
            name: name.to_owned(),
            value,
        }))
    })
}

/// Return original slices, including the separator after each item. Commas
/// inside angle brackets and escaped quotes never split a member.
fn split_quoted(input: &str, delimiter: u8) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut rest = Some(input);
    std::iter::from_fn(move || {
        let text = rest.take()?;
        let bytes = text.as_bytes();
        let mut quoted = false;
        let mut target = false;
        let mut i = 0;
        while i < bytes.len() {
            let byte = bytes[i];
            if quoted {
                if byte == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if byte == b'"' {
                    quoted = false;
                }
            } else if target {
                if byte == b'>' {
                    target = false;
                }
            } else if byte == b'"' {
                quoted = true;
            } else if delimiter == b',' && byte == b'<' {
                target = true;
            } else if byte == delimiter {
                rest = Some(&text[i + 1..]);
                return Some((&text[..i], Some(&text[i..i + 1])));
            }
            i += 1;
        }
        Some((text, None))
    })
}

fn unquote(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            out.push(if ch == '\\' {
                chars.next().unwrap_or(ch)
            } else {
                ch
            });
        }
        out
    } else {
        val.to_owned()
    }
}
