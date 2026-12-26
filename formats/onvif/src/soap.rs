//! ONVIF SOAP 1.2 envelope builders & `TextInspect` parsers for Device (`tds`),
//! Media Profile S (`trt`) / Profile T (`tr2`), PTZ (`tptz`), and SOAP 1.2 `Fault`.

use std::fmt::Write as _;

use wire_codec::{
    StructSchema, TextCursor, TextInspect, WireSchema,
    xml::{XmlReader, write_escaped},
};

use crate::{
    discovery::ONVIF_XML_MAX_DEPTH,
    errors::{OnvifFormatError, OnvifFormatResult},
    ws_security::UsernameToken,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInformation {
    pub manufacturer: String,
    pub model: String,
    pub firmware_version: String,
    pub serial_number: String,
    pub hardware_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnvifService {
    pub namespace: String,
    pub xaddr: String,
    pub version_major: Option<u32>,
    pub version_minor: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaProfileVersion {
    ProfileS,
    ProfileT,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaProfile {
    pub token: String,
    pub name: String,
    pub version: MediaProfileVersion,
    pub video_encoding: Option<String>,
    pub audio_encoding: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamUri {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SoapResponseBody {
    DeviceInformation(DeviceInformation),
    Services(Vec<OnvifService>),
    Profiles(Vec<MediaProfile>),
    StreamUri(StreamUri),
    EmptyOk,
}

/// Parsed ONVIF SOAP 1.2 response envelope.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "onvif_soap_response", spec = media_standards::SOAP_1_2_PART1, syntax = "5")]
#[wire_transient(declaration, doc = "XML declaration header.")]
#[wire_transient(comment, doc = "XML comment node.")]
#[wire_transient(token, doc = "XML markup or character data token.")]
#[wire_scope(
    envelope,
    doc = "SOAP 1.2 envelope carrying an ONVIF response or fault."
)]
#[wire_scope(item, doc = "Repeated service or media profile response element.")]
pub struct SoapResponseEnvelope {
    #[wire(skip)]
    pub body: SoapResponseBody,
}

pub fn build_soap_request(
    token: Option<&UsernameToken>,
    body_xml: &str,
) -> OnvifFormatResult<String> {
    let mut s = String::with_capacity(512 + body_xml.len());
    s.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>");
    s.push_str(
        "<s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" \
         xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" \
         xmlns:tr2=\"http://www.onvif.org/ver20/media/wsdl\" \
         xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\" \
         xmlns:tt=\"http://www.onvif.org/ver10/schema\">",
    );
    s.push_str("<s:Header>");
    if let Some(tok) = token {
        s.push_str(&tok.to_soap_header_xml()?);
    }
    s.push_str("</s:Header><s:Body>");
    s.push_str(body_xml);
    s.push_str("</s:Body></s:Envelope>");
    Ok(s)
}

pub fn body_get_device_information() -> &'static str {
    "<tds:GetDeviceInformation/>"
}

pub fn body_get_services() -> &'static str {
    "<tds:GetServices><tds:IncludeCapability>false</tds:IncludeCapability></tds:GetServices>"
}

pub fn body_get_profiles(version: MediaProfileVersion) -> &'static str {
    match version {
        MediaProfileVersion::ProfileS => "<trt:GetProfiles/>",
        MediaProfileVersion::ProfileT => {
            "<tr2:GetProfiles><tr2:Type>All</tr2:Type></tr2:GetProfiles>"
        }
    }
}

pub fn body_get_stream_uri(
    version: MediaProfileVersion,
    profile_token: &str,
) -> OnvifFormatResult<String> {
    let mut escaped = String::with_capacity(profile_token.len());
    write_escaped(&mut escaped, profile_token)
        .map_err(|_| OnvifFormatError::InvalidXml("invalid profile token"))?;
    Ok(match version {
        MediaProfileVersion::ProfileS => format!(
            "<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream>\
             <tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>\
             <trt:ProfileToken>{escaped}</trt:ProfileToken></trt:GetStreamUri>"
        ),
        MediaProfileVersion::ProfileT => format!(
            "<tr2:GetStreamUri><tr2:Protocol>RTSP</tr2:Protocol>\
             <tr2:ProfileToken>{escaped}</tr2:ProfileToken></tr2:GetStreamUri>"
        ),
    })
}

pub fn body_continuous_move(
    profile_token: &str,
    pan_x: f32,
    tilt_y: f32,
    zoom_x: f32,
) -> OnvifFormatResult<String> {
    let mut escaped = String::with_capacity(profile_token.len());
    write_escaped(&mut escaped, profile_token)
        .map_err(|_| OnvifFormatError::InvalidXml("invalid profile token"))?;
    let mut s = String::with_capacity(256);
    let _ = write!(
        &mut s,
        "<tptz:ContinuousMove><tptz:ProfileToken>{escaped}</tptz:ProfileToken>\
         <tptz:Velocity><tt:PanTilt x=\"{pan_x:.3}\" y=\"{tilt_y:.3}\"/>\
         <tt:Zoom x=\"{zoom_x:.3}\"/></tptz:Velocity></tptz:ContinuousMove>"
    );
    Ok(s)
}

pub fn body_ptz_stop(profile_token: &str, pan_tilt: bool, zoom: bool) -> OnvifFormatResult<String> {
    let mut escaped = String::with_capacity(profile_token.len());
    write_escaped(&mut escaped, profile_token)
        .map_err(|_| OnvifFormatError::InvalidXml("invalid profile token"))?;
    Ok(format!(
        "<tptz:Stop><tptz:ProfileToken>{escaped}</tptz:ProfileToken>\
         <tptz:PanTilt>{pan_tilt}</tptz:PanTilt><tptz:Zoom>{zoom}</tptz:Zoom></tptz:Stop>"
    ))
}

pub fn body_goto_preset(profile_token: &str, preset_token: &str) -> OnvifFormatResult<String> {
    let mut pt = String::new();
    let mut pr = String::new();
    write_escaped(&mut pt, profile_token)
        .map_err(|_| OnvifFormatError::InvalidXml("invalid profile token"))?;
    write_escaped(&mut pr, preset_token)
        .map_err(|_| OnvifFormatError::InvalidXml("invalid preset token"))?;
    Ok(format!(
        "<tptz:GotoPreset><tptz:ProfileToken>{pt}</tptz:ProfileToken>\
         <tptz:PresetToken>{pr}</tptz:PresetToken></tptz:GotoPreset>"
    ))
}

impl SoapResponseEnvelope {
    pub fn parse(input: &str) -> OnvifFormatResult<Self> {
        <Self as TextInspect>::parse_text(input)
    }
}

impl TextInspect for SoapResponseEnvelope {
    type Error = OnvifFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> OnvifFormatResult<Self> {
        let f = &Self::F;
        let input = c.remaining_str();
        let mut xml = XmlReader::new(input, ONVIF_XML_MAX_DEPTH, f.declaration, f.comment);
        let root = xml
            .next_child(c, f.token)?
            .ok_or(OnvifFormatError::InvalidXml("empty SOAP envelope"))?;
        let mut body_result: Option<SoapResponseBody> = None;
        let mut fault: Option<(String, Option<String>, String)> = None;

        xml.element(c, f.envelope, None, root, |ec, reader, _| {
            while let Some(section) = reader.next_child(ec, f.token)? {
                if section.local_name() != "Body" {
                    let _ = reader.skip(ec, &section, f.token)?;
                    continue;
                }
                let mut profiles = Vec::new();
                let mut services = Vec::new();
                while let Some(op) = reader.next_child(ec, f.token)? {
                    match op.local_name() {
                        "Fault" => {
                            let mut code = String::new();
                            let mut subcode = None;
                            let mut reason = String::new();
                            while let Some(fc) = reader.next_child(ec, f.token)? {
                                match fc.local_name() {
                                    "Code" => {
                                        while let Some(cc) = reader.next_child(ec, f.token)? {
                                            match cc.local_name() {
                                                "Value" => code = reader.text(ec, f.token)?.1,
                                                "Subcode" => {
                                                    while let Some(sc) =
                                                        reader.next_child(ec, f.token)?
                                                    {
                                                        if sc.local_name() == "Value" {
                                                            subcode =
                                                                Some(reader.text(ec, f.token)?.1);
                                                        } else {
                                                            let _ =
                                                                reader.skip(ec, &sc, f.token)?;
                                                        }
                                                    }
                                                }
                                                _ => {
                                                    let _ = reader.skip(ec, &cc, f.token)?;
                                                }
                                            }
                                        }
                                    }
                                    "Reason" => {
                                        while let Some(rc) = reader.next_child(ec, f.token)? {
                                            if rc.local_name() == "Text" {
                                                reason = reader.text(ec, f.token)?.1;
                                            } else {
                                                let _ = reader.skip(ec, &rc, f.token)?;
                                            }
                                        }
                                    }
                                    _ => {
                                        let _ = reader.skip(ec, &fc, f.token)?;
                                    }
                                }
                            }
                            fault = Some((code, subcode, reason));
                        }
                        "GetDeviceInformationResponse" => {
                            let mut info = DeviceInformation {
                                manufacturer: String::new(),
                                model: String::new(),
                                firmware_version: String::new(),
                                serial_number: String::new(),
                                hardware_id: String::new(),
                            };
                            while let Some(ch) = reader.next_child(ec, f.token)? {
                                match ch.local_name() {
                                    "Manufacturer" => {
                                        info.manufacturer = reader.text(ec, f.token)?.1
                                    }
                                    "Model" => info.model = reader.text(ec, f.token)?.1,
                                    "FirmwareVersion" => {
                                        info.firmware_version = reader.text(ec, f.token)?.1
                                    }
                                    "SerialNumber" => {
                                        info.serial_number = reader.text(ec, f.token)?.1
                                    }
                                    "HardwareId" => info.hardware_id = reader.text(ec, f.token)?.1,
                                    _ => {
                                        let _ = reader.skip(ec, &ch, f.token)?;
                                    }
                                }
                            }
                            body_result = Some(SoapResponseBody::DeviceInformation(info));
                        }
                        "GetServicesResponse" => {
                            while let Some(svc_tag) = reader.next_child(ec, f.token)? {
                                if svc_tag.local_name() == "Service" {
                                    let idx = services.len() as u32;
                                    let mut svc = OnvifService {
                                        namespace: String::new(),
                                        xaddr: String::new(),
                                        version_major: None,
                                        version_minor: None,
                                    };
                                    reader.element(
                                        ec,
                                        f.item,
                                        Some(idx),
                                        svc_tag,
                                        |sc, sr, _| {
                                            while let Some(ch) = sr.next_child(sc, f.token)? {
                                                match ch.local_name() {
                                                    "Namespace" => {
                                                        svc.namespace = sr.text(sc, f.token)?.1
                                                    }
                                                    "XAddr" => svc.xaddr = sr.text(sc, f.token)?.1,
                                                    "Version" => {
                                                        while let Some(vc) =
                                                            sr.next_child(sc, f.token)?
                                                        {
                                                            match vc.local_name() {
                                                                "Major" => {
                                                                    svc.version_major = sr
                                                                        .text(sc, f.token)?
                                                                        .1
                                                                        .parse()
                                                                        .ok()
                                                                }
                                                                "Minor" => {
                                                                    svc.version_minor = sr
                                                                        .text(sc, f.token)?
                                                                        .1
                                                                        .parse()
                                                                        .ok()
                                                                }
                                                                _ => {
                                                                    let _ =
                                                                        sr.skip(sc, &vc, f.token)?;
                                                                }
                                                            }
                                                        }
                                                    }
                                                    _ => {
                                                        let _ = sr.skip(sc, &ch, f.token)?;
                                                    }
                                                }
                                            }
                                            Ok::<_, OnvifFormatError>(())
                                        },
                                    )?;
                                    services.push(svc);
                                } else {
                                    let _ = reader.skip(ec, &svc_tag, f.token)?;
                                }
                            }
                            body_result = Some(SoapResponseBody::Services(services.clone()));
                        }
                        "GetProfilesResponse" => {
                            let version = if op.name.starts_with("tr2:") {
                                MediaProfileVersion::ProfileT
                            } else {
                                MediaProfileVersion::ProfileS
                            };
                            while let Some(p_tag) = reader.next_child(ec, f.token)? {
                                if p_tag.local_name() == "Profiles" {
                                    let idx = profiles.len() as u32;
                                    let token_attr = p_tag
                                        .attrs
                                        .iter()
                                        .find(|a| a.name == "token")
                                        .map(|a| a.value.to_string())
                                        .unwrap_or_default();
                                    let mut profile = MediaProfile {
                                        token: token_attr,
                                        name: String::new(),
                                        version,
                                        video_encoding: None,
                                        audio_encoding: None,
                                    };
                                    reader.element(ec, f.item, Some(idx), p_tag, |pc, pr, _| {
                                        while let Some(ch) = pr.next_child(pc, f.token)? {
                                            match ch.local_name() {
                                                "Name" => profile.name = pr.text(pc, f.token)?.1,
                                                "VideoEncoderConfiguration" => {
                                                    while let Some(vc) =
                                                        pr.next_child(pc, f.token)?
                                                    {
                                                        if vc.local_name() == "Encoding" {
                                                            profile.video_encoding =
                                                                Some(pr.text(pc, f.token)?.1);
                                                        } else {
                                                            let _ = pr.skip(pc, &vc, f.token)?;
                                                        }
                                                    }
                                                }
                                                "AudioEncoderConfiguration" => {
                                                    while let Some(ac) =
                                                        pr.next_child(pc, f.token)?
                                                    {
                                                        if ac.local_name() == "Encoding" {
                                                            profile.audio_encoding =
                                                                Some(pr.text(pc, f.token)?.1);
                                                        } else {
                                                            let _ = pr.skip(pc, &ac, f.token)?;
                                                        }
                                                    }
                                                }
                                                "Configurations" => {
                                                    while let Some(cc) =
                                                        pr.next_child(pc, f.token)?
                                                    {
                                                        match cc.local_name() {
                                                            "VideoEncoder" => {
                                                                while let Some(vc) =
                                                                    pr.next_child(pc, f.token)?
                                                                {
                                                                    if vc.local_name() == "Encoding"
                                                                    {
                                                                        profile.video_encoding =
                                                                            Some(
                                                                                pr.text(
                                                                                    pc, f.token,
                                                                                )?
                                                                                .1,
                                                                            );
                                                                    } else {
                                                                        let _ = pr.skip(
                                                                            pc, &vc, f.token,
                                                                        )?;
                                                                    }
                                                                }
                                                            }
                                                            "AudioEncoder" => {
                                                                while let Some(ac) =
                                                                    pr.next_child(pc, f.token)?
                                                                {
                                                                    if ac.local_name() == "Encoding"
                                                                    {
                                                                        profile.audio_encoding =
                                                                            Some(
                                                                                pr.text(
                                                                                    pc, f.token,
                                                                                )?
                                                                                .1,
                                                                            );
                                                                    } else {
                                                                        let _ = pr.skip(
                                                                            pc, &ac, f.token,
                                                                        )?;
                                                                    }
                                                                }
                                                            }
                                                            _ => {
                                                                let _ =
                                                                    pr.skip(pc, &cc, f.token)?;
                                                            }
                                                        }
                                                    }
                                                }
                                                _ => {
                                                    let _ = pr.skip(pc, &ch, f.token)?;
                                                }
                                            }
                                        }
                                        Ok::<_, OnvifFormatError>(())
                                    })?;
                                    profiles.push(profile);
                                } else {
                                    let _ = reader.skip(ec, &p_tag, f.token)?;
                                }
                            }
                            body_result = Some(SoapResponseBody::Profiles(profiles.clone()));
                        }
                        "GetStreamUriResponse" => {
                            let mut uri = String::new();
                            while let Some(ch) = reader.next_child(ec, f.token)? {
                                match ch.local_name() {
                                    "Uri" => uri = reader.text(ec, f.token)?.1,
                                    "MediaUri" => {
                                        while let Some(mc) = reader.next_child(ec, f.token)? {
                                            if mc.local_name() == "Uri" {
                                                uri = reader.text(ec, f.token)?.1;
                                            } else {
                                                let _ = reader.skip(ec, &mc, f.token)?;
                                            }
                                        }
                                    }
                                    _ => {
                                        let _ = reader.skip(ec, &ch, f.token)?;
                                    }
                                }
                            }
                            body_result = Some(SoapResponseBody::StreamUri(StreamUri { uri }));
                        }
                        "ContinuousMoveResponse" | "StopResponse" | "GotoPresetResponse" => {
                            let _ = reader.skip(ec, &op, f.token)?;
                            body_result = Some(SoapResponseBody::EmptyOk);
                        }
                        _ => {
                            let _ = reader.skip(ec, &op, f.token)?;
                            if body_result.is_none() {
                                body_result = Some(SoapResponseBody::EmptyOk);
                            }
                        }
                    }
                }
            }
            Ok::<_, OnvifFormatError>(())
        })?;
        xml.finish(c, f.token)?;
        if let Some((code, subcode, reason)) = fault {
            return Err(OnvifFormatError::SoapFault {
                code,
                subcode,
                reason,
            });
        }
        Ok(Self {
            body: body_result.unwrap_or(SoapResponseBody::EmptyOk),
        })
    }
}
