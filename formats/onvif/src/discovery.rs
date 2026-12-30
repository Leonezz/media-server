//! ONVIF WS-Discovery `Probe` and `ProbeMatches` XML encoding and `TextInspect` decoding.

use wire_codec::{
    StructSchema, TextCursor, TextInspect, WireSchema,
    xml::{StartTag, XmlReader, write_escaped},
};

use crate::errors::{OnvifFormatError, OnvifFormatResult};

pub const ONVIF_XML_MAX_DEPTH: usize = 12;
pub const WS_DISCOVERY_MULTICAST_ADDR: &str = "239.255.255.250";
pub const WS_DISCOVERY_PORT: u16 = 3702;

#[derive(Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::WS_DISCOVERY_1_1,syntax="5.3")]
pub struct ProbeMatch {
    /// Address of the discovered endpoint reference.
    #[wire(domain = Identifier)]
    pub endpoint_address: String,
    /// Space-separated endpoint type names.
    #[wire(domain = Structure)]
    pub types: Vec<String>,
    /// Advertised scopes, in discovery order.
    #[wire(domain = Structure)]
    pub scopes: Vec<String>,
    /// Advertised transport addresses, in discovery order.
    #[wire(domain = Structure)]
    pub xaddrs: Vec<String>,
}

impl std::fmt::Debug for ProbeMatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeMatch")
            .field("types", &self.types.len())
            .field("scopes", &self.scopes.len())
            .field("xaddrs", &self.xaddrs.len())
            .finish_non_exhaustive()
    }
}

/// Parsed WS-Discovery `ProbeMatches` SOAP envelope.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "onvif_probe_matches", spec = media_standards::WS_DISCOVERY_1_1, syntax = "5.3")]
#[wire_transient(declaration, domain = Text, doc = "XML declaration header.")]
#[wire_transient(comment, domain = Text, doc = "XML comment node.")]
#[wire_transient(token, domain = Text, doc = "XML markup or character data token.")]
#[wire_scope(
    envelope,
    doc = "SOAP 1.2 envelope enclosing WS-Discovery ProbeMatches."
)]
#[wire_opaque(extension, doc = "Uninterpreted WS-Discovery extension element.")]
pub struct ProbeMatchesDocument {
    /// Message ID that this response refers to.
    #[wire(domain = Identifier)]
    pub relates_to: Option<String>,
    /// Individual WS-Discovery ProbeMatch entries.
    #[wire(rename = "probe_match", domain = Structure)]
    pub matches: Vec<ProbeMatch>,
}

impl ProbeMatchesDocument {
    pub fn build_probe_xml(message_id: &str) -> OnvifFormatResult<String> {
        let mut s = String::with_capacity(512);
        s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
        s.push_str(
            "<e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" \
             xmlns:w=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
             xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" \
             xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\">",
        );
        s.push_str("<e:Header><w:MessageID>");
        write_escaped(&mut s, message_id)
            .map_err(|_| OnvifFormatError::InvalidXml("invalid MessageID"))?;
        s.push_str("</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>");
        s.push_str(
            "<w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header>",
        );
        s.push_str("<e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body></e:Envelope>");
        Ok(s)
    }

    pub fn to_xml(&self, message_id: &str) -> OnvifFormatResult<String> {
        let mut s = String::with_capacity(512);
        let esc = |o: &mut String, v: &str| -> OnvifFormatResult<()> {
            write_escaped(o, v).map_err(|_| OnvifFormatError::InvalidXml("invalid XML char"))
        };
        s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
        s.push_str(
            "<e:Envelope xmlns:e=\"http://www.w3.org/2003/05/soap-envelope\" \
             xmlns:w=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
             xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\">",
        );
        s.push_str("<e:Header><w:MessageID>");
        esc(&mut s, message_id)?;
        s.push_str("</w:MessageID>");
        if let Some(ref rel) = self.relates_to {
            s.push_str("<w:RelatesTo>");
            esc(&mut s, rel)?;
            s.push_str("</w:RelatesTo>");
        }
        s.push_str("<w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</w:Action></e:Header>");
        s.push_str("<e:Body><d:ProbeMatches>");
        for m in &self.matches {
            s.push_str("<d:ProbeMatch><w:EndpointReference><w:Address>");
            esc(&mut s, &m.endpoint_address)?;
            s.push_str("</w:Address></w:EndpointReference><d:Types>");
            esc(&mut s, &m.types.join(" "))?;
            s.push_str("</d:Types><d:Scopes>");
            esc(&mut s, &m.scopes.join(" "))?;
            s.push_str("</d:Scopes><d:XAddrs>");
            esc(&mut s, &m.xaddrs.join(" "))?;
            s.push_str("</d:XAddrs></d:ProbeMatch>");
        }
        s.push_str("</d:ProbeMatches></e:Body></e:Envelope>");
        Ok(s)
    }

    pub fn parse(input: &str) -> OnvifFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }
}

impl TextInspect for ProbeMatchesDocument {
    type Error = OnvifFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> OnvifFormatResult<Self> {
        let f = &Self::F;
        let input = c.remaining_str();
        let mut xml = XmlReader::new(input, ONVIF_XML_MAX_DEPTH, f.declaration, f.comment);
        let root = xml
            .next_child(c, f.token)?
            .ok_or(OnvifFormatError::InvalidXml("empty WS-Discovery message"))?;

        let mut document = Self {
            relates_to: None,
            matches: Vec::new(),
        };
        xml.element(c, f.envelope, None, root, |c, r, root| {
            r.children(
                c,
                &root,
                f.token,
                |c, r, section| -> OnvifFormatResult<()> {
                    match section.local_name() {
                        "Header" => {
                            r.children(c, &section, f.token, |c, r, h| -> OnvifFormatResult<()> {
                                if h.local_name() == "RelatesTo" {
                                    document.relates_to =
                                        Some(r.text_field(c, &h, f.relates_to)?);
                                } else {
                                    r.extension(c, h, f.extension)?;
                                }
                                Ok(())
                            })?
                        }
                        "Body" => r.children(
                            c,
                            &section,
                            f.token,
                            |c, r, body| -> OnvifFormatResult<()> {
                                if body.local_name() == "ProbeMatches" {
                                    document.read_matches(c, r, &body)?;
                                } else {
                                    r.extension(c, body, f.extension)?;
                                }
                                Ok(())
                            },
                        )?,
                        _ => r.extension(c, section, f.extension)?,
                    }
                    Ok(())
                },
            )
        })?;
        xml.finish(c, f.token)?;
        Ok(document)
    }
}

impl ProbeMatchesDocument {
    fn read_matches<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        body: &StartTag<'a>,
    ) -> OnvifFormatResult<()> {
        let f = Self::F;
        r.children(c, body, f.token, |c, r, tag| {
            if tag.local_name() == "ProbeMatch" {
                self.matches.push(r.element(
                    c,
                    f.matches,
                    Some(self.matches.len() as u32),
                    tag,
                    ProbeMatch::read,
                )?);
            } else {
                r.extension(c, tag, f.extension)?;
            }
            Ok(())
        })
    }
}

impl ProbeMatch {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        tag: StartTag<'a>,
    ) -> OnvifFormatResult<Self> {
        let f = Self::F;
        let doc = ProbeMatchesDocument::F;
        let mut item = Self::default();
        r.children(c, &tag, doc.token, |c, r, child| -> OnvifFormatResult<()> {
            match child.local_name() {
                "EndpointReference" => {
                    r.children(c, &child, doc.token, |c, r, er| -> OnvifFormatResult<()> {
                        if er.local_name() == "Address" {
                            item.endpoint_address = r.redacted_field(c, &er, f.endpoint_address)?;
                        } else {
                            r.extension(c, er, doc.extension)?;
                        }
                        Ok(())
                    })?
                }
                "Types" => item.types = words(&r.text_field(c, &child, f.types)?),
                "Scopes" => item.scopes = words(&r.redacted_field(c, &child, f.scopes)?),
                "XAddrs" => item.xaddrs = words(&r.redacted_field(c, &child, f.xaddrs)?),
                _ => r.extension(c, child, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(item)
    }
}

// XML character references may themselves encode whitespace. Keep the source
// span for the complete list and split only the normalized value.
fn words(value: &str) -> Vec<String> {
    value.split_whitespace().map(ToOwned::to_owned).collect()
}
