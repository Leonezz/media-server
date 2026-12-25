//! ONVIF WS-Discovery `Probe` and `ProbeMatches` XML encoding and `TextInspect` decoding.

use wire_codec::{
    StructSchema, TextCursor, TextInspect, WireSchema,
    xml::{XmlReader, write_escaped},
};

use crate::errors::{OnvifFormatError, OnvifFormatResult};

pub const ONVIF_XML_MAX_DEPTH: usize = 12;
pub const WS_DISCOVERY_MULTICAST_ADDR: &str = "239.255.255.250";
pub const WS_DISCOVERY_PORT: u16 = 3702;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeMatch {
    pub endpoint_address: String,
    pub types: Vec<String>,
    pub scopes: Vec<String>,
    pub xaddrs: Vec<String>,
}

/// Parsed WS-Discovery `ProbeMatches` SOAP envelope.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "onvif_probe_matches", spec = media_standards::WS_DISCOVERY_1_1, syntax = "5.3")]
#[wire_transient(declaration, doc = "XML declaration header.")]
#[wire_transient(comment, doc = "XML comment node.")]
#[wire_transient(token, doc = "XML markup or character data token.")]
#[wire_scope(
    envelope,
    doc = "SOAP 1.2 envelope enclosing WS-Discovery ProbeMatches."
)]
#[wire_scope(probe_match, doc = "Individual WS-Discovery ProbeMatch entry.")]
pub struct ProbeMatchesDocument {
    #[wire(skip)]
    pub relates_to: Option<String>,
    #[wire(skip)]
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
        let mut relates_to = None;
        let mut matches = Vec::new();
        xml.element(c, f.envelope, None, root, |ec, reader, _| {
            while let Some(section) = reader.next_child(ec, f.token)? {
                match section.local_name() {
                    "Header" => {
                        while let Some(h) = reader.next_child(ec, f.token)? {
                            if h.local_name() == "RelatesTo" {
                                relates_to = Some(reader.text(ec, f.token)?.1);
                            } else {
                                let _ = reader.skip(ec, &h, f.token)?;
                            }
                        }
                    }
                    "Body" => {
                        while let Some(b) = reader.next_child(ec, f.token)? {
                            if b.local_name() == "ProbeMatches" {
                                while let Some(pm) = reader.next_child(ec, f.token)? {
                                    if pm.local_name() == "ProbeMatch" {
                                        let idx = matches.len() as u32;
                                        let mut item = ProbeMatch {
                                            endpoint_address: String::new(),
                                            types: Vec::new(),
                                            scopes: Vec::new(),
                                            xaddrs: Vec::new(),
                                        };
                                        reader.element(
                                            ec,
                                            f.probe_match,
                                            Some(idx),
                                            pm,
                                            |mc, mr, _| {
                                                while let Some(ch) = mr.next_child(mc, f.token)? {
                                                    match ch.local_name() {
                                                        "EndpointReference" => {
                                                            while let Some(er) =
                                                                mr.next_child(mc, f.token)?
                                                            {
                                                                if er.local_name() == "Address" {
                                                                    item.endpoint_address =
                                                                        mr.text(mc, f.token)?.1;
                                                                } else {
                                                                    let _ =
                                                                        mr.skip(mc, &er, f.token)?;
                                                                }
                                                            }
                                                        }
                                                        "Types" => {
                                                            item.types = mr
                                                                .text(mc, f.token)?
                                                                .1
                                                                .split_whitespace()
                                                                .map(ToOwned::to_owned)
                                                                .collect();
                                                        }
                                                        "Scopes" => {
                                                            item.scopes = mr
                                                                .text(mc, f.token)?
                                                                .1
                                                                .split_whitespace()
                                                                .map(ToOwned::to_owned)
                                                                .collect();
                                                        }
                                                        "XAddrs" => {
                                                            item.xaddrs = mr
                                                                .text(mc, f.token)?
                                                                .1
                                                                .split_whitespace()
                                                                .map(ToOwned::to_owned)
                                                                .collect();
                                                        }
                                                        _ => {
                                                            let _ = mr.skip(mc, &ch, f.token)?;
                                                        }
                                                    }
                                                }
                                                Ok::<_, OnvifFormatError>(())
                                            },
                                        )?;
                                        matches.push(item);
                                    } else {
                                        let _ = reader.skip(ec, &pm, f.token)?;
                                    }
                                }
                            } else {
                                let _ = reader.skip(ec, &b, f.token)?;
                            }
                        }
                    }
                    _ => {
                        let _ = reader.skip(ec, &section, f.token)?;
                    }
                }
            }
            Ok::<_, OnvifFormatError>(())
        })?;
        xml.finish(c, f.token)?;
        Ok(Self {
            relates_to,
            matches,
        })
    }
}
