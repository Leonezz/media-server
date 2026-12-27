//! GB/T 28181 `Application/MANSCDP+xml` parser & serializer using `wire_codec::xml::XmlReader`.

use std::fmt::Write as _;

use wire_codec::{
    StructSchema, TextCursor, TextInspect, WireInspect, WireSchema,
    xml::{StartTag, XmlReader, write_escaped},
};

use crate::{
    errors::{SipFormatError, SipFormatResult},
    ptz::GbPtzCommand,
};

pub const MANSCDP_MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="catalog_item", spec=media_standards::GB_T_28181_2022, syntax="Annex A.2")]
pub struct CatalogItem {
    /// Identifier of this catalog device or channel.
    pub device_id: String,
    /// Device or channel name.
    pub name: String,
    /// Manufacturer of the listed device.
    pub manufacturer: String,
    /// Device model designation.
    pub model: String,
    /// Online or offline status of this entry.
    pub status: String,
    /// Whether the entry can have child devices.
    pub parental: Option<String>,
    /// Identifier of the parent in the catalog hierarchy.
    pub parent_id: Option<String>,
}

/// GB/T 28181 MANSCDP+XML control, query, notify, and response document.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "manscdp_message", spec = media_standards::GB_T_28181_2022, syntax = "Annex A.2")]
#[wire_transient(declaration, doc = "XML declaration header.")]
#[wire_transient(comment, doc = "XML comment node.")]
#[wire_transient(token, doc = "XML markup or character data token.")]
#[wire_scope(root, doc = "Top-level MANSCDP command element.")]
#[wire_opaque(extension, doc = "Uninterpreted extension element.")]
#[wire_transient(
    num,
    doc = "Number of items in this DeviceList, independent of the catalog total."
)]
#[wire_scope(item, doc = "Repeated catalog DeviceList Item element.")]
pub enum ManscdpMessage {
    KeepaliveNotify {
        sn: u32,
        device_id: String,
        status: String,
    },
    CatalogQuery {
        sn: u32,
        device_id: String,
    },
    CatalogResponse {
        sn: u32,
        device_id: String,
        sum_num: usize,
        items: Vec<CatalogItem>,
    },
    DeviceInfoQuery {
        sn: u32,
        device_id: String,
    },
    DeviceInfoResponse {
        sn: u32,
        device_id: String,
        manufacturer: String,
        model: String,
        firmware: String,
        result: String,
    },
    DeviceControlPtz {
        sn: u32,
        device_id: String,
        ptz_cmd: GbPtzCommand,
    },
    BroadcastNotify {
        sn: u32,
        source_id: String,
        target_id: String,
    },
    BroadcastResponse {
        sn: u32,
        device_id: String,
        result: String,
    },
}

impl ManscdpMessage {
    pub fn to_xml(&self) -> SipFormatResult<String> {
        let mut s = String::with_capacity(256);
        s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\r\n");
        let esc = |out: &mut String, val: &str| -> SipFormatResult<()> {
            write_escaped(out, val).map_err(|_| SipFormatError::InvalidManscdp {
                reason: "invalid XML character",
            })
        };
        match self {
            Self::KeepaliveNotify {
                sn,
                device_id,
                status,
            } => {
                s.push_str("<Notify><CmdType>Keepalive</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                s.push_str("</DeviceID><Status>");
                esc(&mut s, status)?;
                s.push_str("</Status></Notify>\r\n");
            }
            Self::CatalogQuery { sn, device_id } => {
                s.push_str("<Query><CmdType>Catalog</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                s.push_str("</DeviceID></Query>\r\n");
            }
            Self::CatalogResponse {
                sn,
                device_id,
                sum_num,
                items,
            } => {
                s.push_str("<Response><CmdType>Catalog</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                let _ = write!(
                    &mut s,
                    "</DeviceID><SumNum>{sum_num}</SumNum><DeviceList Num=\"{}\">",
                    items.len()
                );
                for item in items {
                    s.push_str("<Item><DeviceID>");
                    esc(&mut s, &item.device_id)?;
                    s.push_str("</DeviceID><Name>");
                    esc(&mut s, &item.name)?;
                    s.push_str("</Name><Manufacturer>");
                    esc(&mut s, &item.manufacturer)?;
                    s.push_str("</Manufacturer><Model>");
                    esc(&mut s, &item.model)?;
                    s.push_str("</Model><Status>");
                    esc(&mut s, &item.status)?;
                    s.push_str("</Status>");
                    if let Some(ref p) = item.parental {
                        s.push_str("<Parental>");
                        esc(&mut s, p)?;
                        s.push_str("</Parental>");
                    }
                    if let Some(ref pid) = item.parent_id {
                        s.push_str("<ParentID>");
                        esc(&mut s, pid)?;
                        s.push_str("</ParentID>");
                    }
                    s.push_str("</Item>");
                }
                s.push_str("</DeviceList></Response>\r\n");
            }
            Self::DeviceInfoQuery { sn, device_id } => {
                s.push_str("<Query><CmdType>DeviceInfo</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                s.push_str("</DeviceID></Query>\r\n");
            }
            Self::DeviceInfoResponse {
                sn,
                device_id,
                manufacturer,
                model,
                firmware,
                result,
            } => {
                s.push_str("<Response><CmdType>DeviceInfo</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                s.push_str("</DeviceID><Result>");
                esc(&mut s, result)?;
                s.push_str("</Result><Manufacturer>");
                esc(&mut s, manufacturer)?;
                s.push_str("</Manufacturer><Model>");
                esc(&mut s, model)?;
                s.push_str("</Model><Firmware>");
                esc(&mut s, firmware)?;
                s.push_str("</Firmware></Response>\r\n");
            }
            Self::DeviceControlPtz {
                sn,
                device_id,
                ptz_cmd,
            } => {
                s.push_str("<Control><CmdType>DeviceControl</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                let _ = write!(
                    &mut s,
                    "</DeviceID><PTZCmd>{}</PTZCmd></Control>\r\n",
                    ptz_cmd.to_hex()
                );
            }
            Self::BroadcastNotify {
                sn,
                source_id,
                target_id,
            } => {
                s.push_str("<Notify><CmdType>Broadcast</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><SourceID>");
                esc(&mut s, source_id)?;
                s.push_str("</SourceID><TargetID>");
                esc(&mut s, target_id)?;
                s.push_str("</TargetID></Notify>\r\n");
            }
            Self::BroadcastResponse {
                sn,
                device_id,
                result,
            } => {
                s.push_str("<Response><CmdType>Broadcast</CmdType>");
                let _ = write!(&mut s, "<SN>{sn}</SN><DeviceID>");
                esc(&mut s, device_id)?;
                s.push_str("</DeviceID><Result>");
                esc(&mut s, result)?;
                s.push_str("</Result></Response>\r\n");
            }
        }
        Ok(s)
    }

    pub fn parse(input: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }
}

#[derive(Default, WireSchema)]
#[wire(name="manscdp_fields",spec=media_standards::GB_T_28181_2022, syntax="Annex A.2")]
struct ManscdpScratch {
    /// Command name qualified by the root element.
    cmd_type: String,
    /// Serial number correlating a request and its response.
    sn: Option<u32>,
    /// Device or channel addressed by the command.
    device_id: String,
    /// Current device status in a keepalive notification.
    status: String,
    /// Total number of matching catalog entries across all pages.
    sum_num: usize,
    /// Catalog entries carried by this response.
    #[wire(rename = "device_list")]
    items: Vec<CatalogItem>,
    /// Device manufacturer.
    manufacturer: String,
    /// Device model designation.
    model: String,
    /// Device firmware version.
    firmware: String,
    /// Reported result of the operation.
    result: String,
    /// Hexadecimal encoding of the eight-byte PTZ command.
    ptz_cmd: Option<SipFormatResult<GbPtzCommand>>,
    /// Source device of the audio broadcast.
    source_id: String,
    /// Destination device of the audio broadcast.
    target_id: String,
}

impl TextInspect for ManscdpMessage {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let input = c.remaining_str();
        let mut xml = XmlReader::new(input, MANSCDP_MAX_DEPTH, f.declaration, f.comment);
        let root = xml
            .next_child(c, f.token)?
            .ok_or(SipFormatError::InvalidManscdp {
                reason: "empty XML document",
            })?;
        let root_name = root.local_name().to_owned();
        let mut scratch = ManscdpScratch::default();

        let fields = ManscdpScratch::F;
        xml.element(c, f.root, None, root, |rc, reader, root| {
            reader.children(
                rc,
                &root,
                f.token,
                |rc, reader, child| -> SipFormatResult<()> {
                    match child.local_name() {
                        "CmdType" => {
                            scratch.cmd_type = reader.text_field(rc, &child, fields.cmd_type)?
                        }
                        "SN" => {
                            let (raw, value) = reader.scalar(rc, &child, fields.sn)?;
                            scratch.sn = Some(rc.try_map_uint_str(fields.sn, raw, |_| {
                                let sn = value.parse::<u32>().map_err(|_| {
                                    SipFormatError::InvalidManscdp {
                                        reason: "invalid SN integer",
                                    }
                                })?;
                                Ok::<_, SipFormatError>((u64::from(sn), sn))
                            })?);
                        }
                        "DeviceID" => {
                            scratch.device_id =
                                reader.redacted_field(rc, &child, fields.device_id)?
                        }
                        "Status" => {
                            scratch.status = reader.text_field(rc, &child, fields.status)?
                        }
                        "SumNum" => {
                            let (raw, value) = reader.scalar(rc, &child, fields.sum_num)?;
                            scratch.sum_num = rc
                                .try_map_uint_str(fields.sum_num, raw, |_| catalog_count(&value))?;
                        }
                        "Manufacturer" => {
                            scratch.manufacturer =
                                reader.text_field(rc, &child, fields.manufacturer)?
                        }
                        "Model" => scratch.model = reader.text_field(rc, &child, fields.model)?,
                        "Firmware" => {
                            scratch.firmware = reader.text_field(rc, &child, fields.firmware)?
                        }
                        "Result" => {
                            scratch.result = reader.text_field(rc, &child, fields.result)?
                        }
                        "PTZCmd" => {
                            let (raw, text) = reader.scalar(rc, &child, fields.ptz_cmd)?;
                            scratch.ptz_cmd = Some(
                                rc.try_map_str(fields.ptz_cmd, raw, |_| {
                                    GbPtzCommand::hex_bytes(&text)
                                })
                                .and_then(|bytes| {
                                    if C::TRACING {
                                        let decoded = bytes::Bytes::copy_from_slice(&bytes);
                                        let report = GbPtzCommand::inspect_bytes(decoded.clone());
                                        rc.attach_decoded_to_last(
                                            "ptz_command",
                                            decoded,
                                            report.tree,
                                        );
                                        report.parsed
                                    } else {
                                        GbPtzCommand::from_bytes(&bytes)
                                    }
                                }),
                            );
                        }
                        "SourceID" => {
                            scratch.source_id =
                                reader.redacted_field(rc, &child, fields.source_id)?
                        }
                        "TargetID" => {
                            scratch.target_id =
                                reader.redacted_field(rc, &child, fields.target_id)?
                        }
                        "DeviceList" => {
                            reader.element(rc, fields.items, None, child, |c, r, list| {
                                scratch.read_device_list(c, r, list)
                            })?
                        }
                        _ => reader.extension(rc, child, f.extension)?,
                    }
                    Ok(())
                },
            )
        })?;
        xml.finish(c, f.token)?;

        let sn = scratch.sn.ok_or(SipFormatError::InvalidManscdp {
            reason: "missing SN element",
        })?;
        match (root_name.as_str(), scratch.cmd_type.as_str()) {
            ("Notify", "Keepalive") => Ok(Self::KeepaliveNotify {
                sn,
                device_id: scratch.device_id,
                status: if scratch.status.is_empty() {
                    "OK".to_owned()
                } else {
                    scratch.status
                },
            }),
            ("Query", "Catalog") => Ok(Self::CatalogQuery {
                sn,
                device_id: scratch.device_id,
            }),
            ("Response", "Catalog") => Ok(Self::CatalogResponse {
                sn,
                device_id: scratch.device_id,
                sum_num: scratch.sum_num,
                items: scratch.items,
            }),
            ("Query", "DeviceInfo") => Ok(Self::DeviceInfoQuery {
                sn,
                device_id: scratch.device_id,
            }),
            ("Response", "DeviceInfo") => Ok(Self::DeviceInfoResponse {
                sn,
                device_id: scratch.device_id,
                manufacturer: scratch.manufacturer,
                model: scratch.model,
                firmware: scratch.firmware,
                result: scratch.result,
            }),
            ("Control", "DeviceControl") => {
                let ptz_cmd = scratch.ptz_cmd.ok_or(SipFormatError::InvalidManscdp {
                    reason: "missing PTZCmd element",
                })??;
                Ok(Self::DeviceControlPtz {
                    sn,
                    device_id: scratch.device_id,
                    ptz_cmd,
                })
            }
            ("Notify", "Broadcast") => Ok(Self::BroadcastNotify {
                sn,
                source_id: scratch.source_id,
                target_id: scratch.target_id,
            }),
            ("Response", "Broadcast") => Ok(Self::BroadcastResponse {
                sn,
                device_id: scratch.device_id,
                result: scratch.result,
            }),
            _ => Err(SipFormatError::InvalidManscdp {
                reason: "unsupported root/CmdType combination",
            }),
        }
    }
}

fn catalog_count(value: &str) -> SipFormatResult<(u64, usize)> {
    let n = value
        .parse::<usize>()
        .map_err(|_| SipFormatError::InvalidManscdp {
            reason: "invalid catalog count",
        })?;
    Ok((n as u64, n))
}

impl ManscdpScratch {
    fn read_device_list<'a, C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        r: &mut XmlReader<'a>,
        list: StartTag<'a>,
    ) -> SipFormatResult<()> {
        let f = ManscdpMessage::F;
        // SumNum is the total across pages. Never reserve storage from either advertised count.
        let declared = list
            .attrs
            .iter()
            .find(|a| a.name == "Num")
            .map(|a| c.try_map_uint_str(f.num, a.raw, |_| catalog_count(&a.value)))
            .transpose()?;
        let start = self.items.len();
        r.children(c, &list, f.token, |c, r, tag| -> SipFormatResult<()> {
            if tag.local_name() == "Item" {
                let idx = u32::try_from(self.items.len()).map_err(|_| {
                    SipFormatError::InvalidManscdp {
                        reason: "too many catalog entries",
                    }
                })?;
                self.items
                    .push(r.element(c, f.item, Some(idx), tag, CatalogItem::read)?);
            } else {
                r.extension(c, tag, f.extension)?;
            }
            Ok(())
        })?;
        if declared.is_some_and(|n| n != self.items.len() - start) {
            return Err(SipFormatError::InvalidManscdp {
                reason: "DeviceList Num does not match item count",
            });
        }
        Ok(())
    }
}

impl CatalogItem {
    fn read<'a, C: TextCursor<'a>>(
        c: &mut C,
        r: &mut XmlReader<'a>,
        tag: StartTag<'a>,
    ) -> SipFormatResult<Self> {
        let doc = ManscdpMessage::F;
        let f = Self::F;
        let mut item = Self {
            device_id: String::new(),
            name: String::new(),
            manufacturer: String::new(),
            model: String::new(),
            status: "ON".to_owned(),
            parental: None,
            parent_id: None,
        };
        r.children(c, &tag, doc.token, |c, r, field| -> SipFormatResult<()> {
            match field.local_name() {
                "DeviceID" => item.device_id = r.redacted_field(c, &field, f.device_id)?,
                "Name" => item.name = r.text_field(c, &field, f.name)?,
                "Manufacturer" => item.manufacturer = r.text_field(c, &field, f.manufacturer)?,
                "Model" => item.model = r.text_field(c, &field, f.model)?,
                "Status" => item.status = r.text_field(c, &field, f.status)?,
                "Parental" => item.parental = Some(r.text_field(c, &field, f.parental)?),
                "ParentID" => item.parent_id = Some(r.redacted_field(c, &field, f.parent_id)?),
                _ => r.extension(c, field, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, NodeStatus};

    const PAGE: &str = concat!(
        "<Response><CmdType>Catalog</CmdType><SN>42</SN><DeviceID>PRIVATE</DeviceID>",
        "<SumNum>30</SumNum><DeviceList Num=\"2\"><Item><DeviceID>a</DeviceID>",
        "<Name>门&amp;廊</Name><Model/><Status>OFF</Status><Unknown><Item/></Unknown></Item>",
        "<Item><DeviceID>b</DeviceID><Name>摄像机</Name><ParentID>a</ParentID></Item>",
        "</DeviceList></Response>"
    );

    #[test]
    fn catalog_page_counts_and_raw_spans() {
        let report = ManscdpMessage::inspect_text(PAGE);
        let decoded = ManscdpMessage::parse(PAGE).unwrap();
        assert_eq!(report.parsed.unwrap(), decoded);
        let ManscdpMessage::CatalogResponse {
            sn, sum_num, items, ..
        } = decoded
        else {
            panic!()
        };
        assert_eq!((sn, sum_num, items.len()), (42, 30, 2));
        assert_eq!(items[0].name, "门&廊");
        assert!(items[0].model.is_empty());
        assert_eq!(items[0].status, "OFF");
        assert_eq!(items[1].parent_id.as_deref(), Some("a"));
        for (field, expected) in [
            ("cmd_type", "Catalog"),
            ("sn", "42"),
            ("device_id", "PRIVATE"),
            ("sum_num", "30"),
            ("device_list.num", "2"),
            ("device_list.item[0].name", "门&amp;廊"),
            ("device_list.item[0].status", "OFF"),
            ("device_list.item[1].name", "摄像机"),
            ("device_list.item[1].parent_id", "a"),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("manscdp_message.root.{field}"))
                .unwrap_or_else(|| panic!("{field}"));
            assert_eq!(&PAGE[node.span.byte_range()], expected);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
        assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        for (n, _) in PAGE.char_indices() {
            assert!(ManscdpMessage::parse(&PAGE[..n]).is_err(), "{n}");
            assert!(
                ManscdpMessage::inspect_text(&PAGE[..n]).parsed.is_err(),
                "{n}"
            );
        }
    }

    #[test]
    fn invalid_counts_point_to_their_own_text_and_empty_lists_stop_at_their_end() {
        for (field, original) in [
            ("sn", "42"),
            ("sum_num", "30"),
            ("device_list.num", "\"2\""),
        ] {
            let xml = PAGE.replacen(
                original,
                if original.starts_with('"') {
                    "\"bad\""
                } else {
                    "bad"
                },
                1,
            );
            let report = ManscdpMessage::inspect_text(&xml);
            assert!(report.parsed.is_err());
            assert!(ManscdpMessage::parse(&xml).is_err());
            let field = report
                .tree
                .find_by_path(&format!("manscdp_message.root.{field}"))
                .unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(&xml[field.span.byte_range()], "bad");
        }
        let wrong = PAGE.replace("Num=\"2\"", "Num=\"3\"");
        assert!(ManscdpMessage::parse(&wrong).is_err());
        assert!(ManscdpMessage::inspect_text(&wrong).parsed.is_err());
        let empty = "<Response><CmdType>Catalog</CmdType><DeviceList Num=\"0\"/><SN>3</SN><SumNum>0</SumNum></Response>";
        assert!(
            matches!(ManscdpMessage::parse(empty).unwrap(),ManscdpMessage::CatalogResponse{sn:3,sum_num:0,items,..} if items.is_empty())
        );
    }
}
