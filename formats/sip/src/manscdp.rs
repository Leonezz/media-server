//! GB/T 28181 `Application/MANSCDP+xml` parser & serializer using `wire_codec::xml::XmlReader`.

use std::fmt::Write as _;

use wire_codec::{
    StructSchema, TextCursor, TextInspect, WireInspect, WireSchema,
    xml::{XmlReader, write_escaped},
};

use crate::{
    errors::{SipFormatError, SipFormatResult},
    ptz::GbPtzCommand,
};

pub const MANSCDP_MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogItem {
    pub device_id: String,
    pub name: String,
    pub manufacturer: String,
    pub model: String,
    pub status: String,
    pub parental: Option<String>,
    pub parent_id: Option<String>,
}

/// GB/T 28181 MANSCDP+XML control, query, notify, and response document.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "manscdp_message", spec = media_standards::GB_T_28181_2022, syntax = "Annex A.2")]
#[wire_transient(declaration, doc = "XML declaration header.")]
#[wire_transient(comment, doc = "XML comment node.")]
#[wire_transient(token, doc = "XML markup or character data token.")]
#[wire_scope(root, doc = "Top-level MANSCDP command element.")]
#[wire_scope(item, doc = "Repeated catalog DeviceList Item element.")]
pub enum ManscdpMessage {
    KeepaliveNotify {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
        #[wire(skip)]
        status: String,
    },
    CatalogQuery {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
    },
    CatalogResponse {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
        #[wire(skip)]
        sum_num: usize,
        #[wire(skip)]
        items: Vec<CatalogItem>,
    },
    DeviceInfoQuery {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
    },
    DeviceInfoResponse {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
        #[wire(skip)]
        manufacturer: String,
        #[wire(skip)]
        model: String,
        #[wire(skip)]
        firmware: String,
        #[wire(skip)]
        result: String,
    },
    DeviceControlPtz {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
        #[wire(skip)]
        ptz_cmd: GbPtzCommand,
    },
    BroadcastNotify {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        source_id: String,
        #[wire(skip)]
        target_id: String,
    },
    BroadcastResponse {
        #[wire(skip)]
        sn: u32,
        #[wire(skip)]
        device_id: String,
        #[wire(skip)]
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

        xml.element(c, f.root, None, root, |rc, reader, _| {
            while let Some(child) = reader.next_child(rc, f.token)? {
                match child.local_name() {
                    "CmdType" => {
                        let (_, v) = reader.text(rc, f.token)?;
                        scratch.cmd_type = v;
                    }
                    "SN" => {
                        let (_, v) = reader.text(rc, f.token)?;
                        scratch.sn =
                            Some(
                                v.parse::<u32>()
                                    .map_err(|_| SipFormatError::InvalidManscdp {
                                        reason: "invalid SN integer",
                                    })?,
                            );
                    }
                    "DeviceID" => {
                        scratch.device_id = reader.text(rc, f.token)?.1;
                    }
                    "Status" => {
                        scratch.status = reader.text(rc, f.token)?.1;
                    }
                    "SumNum" => {
                        let (_, v) = reader.text(rc, f.token)?;
                        scratch.sum_num =
                            v.parse::<usize>()
                                .map_err(|_| SipFormatError::InvalidManscdp {
                                    reason: "invalid SumNum",
                                })?;
                    }
                    "Manufacturer" => scratch.manufacturer = reader.text(rc, f.token)?.1,
                    "Model" => scratch.model = reader.text(rc, f.token)?.1,
                    "Firmware" => scratch.firmware = reader.text(rc, f.token)?.1,
                    "Result" => scratch.result = reader.text(rc, f.token)?.1,
                    "PTZCmd" => {
                        let (raw, text) = reader.text(rc, f.token)?;
                        scratch.ptz_cmd = Some(
                            rc.try_map_str(ManscdpScratch::F.ptz_cmd, raw, |_| {
                                GbPtzCommand::hex_bytes(&text)
                            })
                            .and_then(|bytes| {
                                if C::TRACING {
                                    let decoded = bytes::Bytes::copy_from_slice(&bytes);
                                    let report = GbPtzCommand::inspect_bytes(decoded.clone());
                                    rc.attach_decoded_to_last("ptz_command", decoded, report.tree);
                                    report.parsed
                                } else {
                                    GbPtzCommand::from_bytes(&bytes)
                                }
                            }),
                        );
                    }
                    "SourceID" => scratch.source_id = reader.text(rc, f.token)?.1,
                    "TargetID" => scratch.target_id = reader.text(rc, f.token)?.1,
                    "DeviceList" => {
                        while let Some(item_tag) = reader.next_child(rc, f.token)? {
                            if item_tag.local_name() == "Item" {
                                let idx = scratch.items.len() as u32;
                                let mut item = CatalogItem {
                                    device_id: String::new(),
                                    name: String::new(),
                                    manufacturer: String::new(),
                                    model: String::new(),
                                    status: "ON".to_owned(),
                                    parental: None,
                                    parent_id: None,
                                };
                                reader.element(rc, f.item, Some(idx), item_tag, |ic, ir, _| {
                                    while let Some(field) = ir.next_child(ic, f.token)? {
                                        match field.local_name() {
                                            "DeviceID" => item.device_id = ir.text(ic, f.token)?.1,
                                            "Name" => item.name = ir.text(ic, f.token)?.1,
                                            "Manufacturer" => {
                                                item.manufacturer = ir.text(ic, f.token)?.1
                                            }
                                            "Model" => item.model = ir.text(ic, f.token)?.1,
                                            "Status" => item.status = ir.text(ic, f.token)?.1,
                                            "Parental" => {
                                                item.parental = Some(ir.text(ic, f.token)?.1)
                                            }
                                            "ParentID" => {
                                                item.parent_id = Some(ir.text(ic, f.token)?.1)
                                            }
                                            _ => {
                                                let _ = ir.skip(ic, &field, f.token)?;
                                            }
                                        }
                                    }
                                    Ok::<_, SipFormatError>(())
                                })?;
                                scratch.items.push(item);
                            } else {
                                let _ = reader.skip(rc, &item_tag, f.token)?;
                            }
                        }
                    }
                    _ => {
                        let _ = reader.skip(rc, &child, f.token)?;
                    }
                }
            }
            Ok::<_, SipFormatError>(())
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
