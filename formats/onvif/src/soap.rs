//! ONVIF SOAP 1.2 envelope builders & `TextInspect` parsers for Device (`tds`),
//! Media Profile S (`trt`) / Profile T (`tr2`), PTZ (`tptz`), and SOAP 1.2 `Fault`.

use std::fmt::Write as _;

use wire_codec::{
    StructSchema, SyntaxValue, TextCursor, TextInspect, WireSchema,
    xml::{StartTag, XmlReader, write_escaped},
};

use crate::{
    discovery::ONVIF_XML_MAX_DEPTH,
    errors::{OnvifFormatError, OnvifFormatResult},
    ws_security::UsernameToken,
};

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ONVIF_CORE_SPEC)]
pub struct DeviceInformation {
    /// Manufacturer of the responding device.
    #[wire(domain = Text)]
    pub manufacturer: String,
    /// Model designation of the device.
    #[wire(domain = Text)]
    pub model: String,
    /// Installed firmware version.
    #[wire(domain = Text)]
    pub firmware_version: String,
    /// Serial number assigned to this device.
    #[wire(domain = Identifier)]
    pub serial_number: String,
    /// Identifier of the hardware platform.
    #[wire(domain = Identifier)]
    pub hardware_id: String,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ONVIF_CORE_SPEC)]
pub struct OnvifService {
    /// Namespace identifying the service specification.
    #[wire(domain = Identifier)]
    pub namespace: String,
    /// Address of the service endpoint.
    #[wire(domain = Text)]
    pub xaddr: String,
    /// Major version of the service specification.
    #[wire(domain = Numeric)]
    pub version_major: Option<u32>,
    /// Minor version of the service specification.
    #[wire(domain = Numeric)]
    pub version_minor: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "onvif.media_profile_version")]
pub enum MediaProfileVersion {
    /// Profile representation selected by the Media1 namespace.
    #[inspect(value = "Profile S")]
    ProfileS,
    /// Profile representation selected by the Media2 namespace.
    #[inspect(value = "Profile T")]
    ProfileT,
}

// The two generations share these fields. Cover the explicit enumerations
// in onvif.xsd, leaving other media subtypes available to the application.
wire_codec::value_table! {
    VideoEncoding, "onvif.video_encoding", media_standards::ONVIF_CORE_SPEC,
    "onvif.xsd VideoEncoding and VideoEncodingMimeNames",
    [
        (Text("H264"), Assigned, "H.264", "Advanced Video Coding."),
        (Text("H265"), Assigned, "H.265", "High Efficiency Video Coding."),
        (Text("JPEG"), Assigned, "JPEG", "JPEG image encoding."),
        (Text("MPEG4"), Assigned, "MPEG-4 Visual", "Media1 MPEG-4 video encoding."),
        (Text("MPV4-ES"), Assigned, "MPEG-4 Visual", "Media2 schema spelling of the MP4V-ES subtype retained for compatibility."),
    ]
}

wire_codec::value_table! {
    AudioEncoding, "onvif.audio_encoding", media_standards::ONVIF_CORE_SPEC,
    "onvif.xsd AudioEncoding and AudioEncodingMimeNames",
    [
        (Text("AAC"), Assigned, "AAC", "Media1 Advanced Audio Coding."),
        (Text("G711"), Assigned, "G.711", "Media1 G.711 audio encoding."),
        (Text("G726"), Assigned, "G.726", "G.726 ADPCM at 16, 24, 32 or 40 kbit/s."),
        (Text("MP4A-LATM"), Assigned, "MP4A-LATM", "MPEG-4 audio in the Low-overhead Audio Transport Multiplex."),
        (Text("PCMU"), Assigned, "PCMU", "G.711 mu-law audio."),
        (Text("mpeg4-generic"), Assigned, "MPEG-4 generic", "Generic MPEG-4 elementary stream payload for audio."),
    ]
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ONVIF_CORE_SPEC)]
#[wire_computed(
    profile_version, values = MediaProfileVersion,
    doc = "Profile representation inferred from the media namespace of GetProfilesResponse. This does not establish device certification."
)]
pub struct MediaProfile {
    /// Unique token identifying the media profile.
    #[wire(domain = Identifier)]
    pub token: String,
    /// Display name of this profile.
    #[wire(domain = Text)]
    pub name: String,
    #[wire(skip)]
    pub version: MediaProfileVersion,
    /// Video encoding name from the Media1 or Media2 encoder configuration.
    #[wire(values = VideoEncoding)]
    pub video_encoding: Option<String>,
    /// Audio encoding name from the Media1 or Media2 encoder configuration.
    #[wire(values = AudioEncoding)]
    pub audio_encoding: Option<String>,
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ONVIF_CORE_SPEC)]
pub struct StreamUri {
    /// URI for initiating a media streaming session.
    #[wire(domain = Text)]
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
#[wire_transient(declaration, domain = Text, doc = "XML declaration header.")]
#[wire_transient(comment, domain = Text, doc = "XML comment node.")]
#[wire_transient(token, domain = Text, doc = "XML markup or character data token.")]
#[wire_scope(
    envelope,
    doc = "SOAP 1.2 envelope carrying an ONVIF response or fault."
)]
#[wire_scope(item, doc = "Repeated service or media profile response element.")]
#[wire_scope(fault, doc = "SOAP fault returned instead of operation data.")]
#[wire_opaque(extension, doc = "Uninterpreted SOAP header or response extension.")]
pub struct SoapResponseEnvelope {
    /// Result of one ONVIF operation.
    #[wire(domain = Structure)]
    pub body: SoapResponseBody,
}

impl std::fmt::Debug for DeviceInformation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceInformation")
            .field("manufacturer", &self.manufacturer)
            .field("model", &self.model)
            .field("firmware_version", &self.firmware_version)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for OnvifService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnvifService")
            .field("version_major", &self.version_major)
            .field("version_minor", &self.version_minor)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for MediaProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MediaProfile")
            .field("version", &self.version)
            .field("video_encoding", &self.video_encoding)
            .field("audio_encoding", &self.audio_encoding)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for StreamUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamUri").finish_non_exhaustive()
    }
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

        let mut body = SoapResponseBody::EmptyOk;
        let mut fault = None;
        xml.element(c, f.envelope, None, root, |c, r, root| {
            r.children(
                c,
                &root,
                f.token,
                |c, r, section| -> OnvifFormatResult<()> {
                    if section.local_name() != "Body" {
                        r.extension(c, section, f.extension)?;
                        return Ok(());
                    }
                    r.element(c, f.body, None, section, |c, r, section| {
                        r.children(c, &section, f.token, |c, r, op| -> OnvifFormatResult<()> {
                            match op.local_name() {
                                "Fault" => {
                                    fault = Some(r.element(c, f.fault, None, op, Fault::read)?)
                                }
                                "GetDeviceInformationResponse" => {
                                    body = SoapResponseBody::DeviceInformation(
                                        DeviceInformation::read(c, r, &op)?,
                                    )
                                }
                                "GetServicesResponse" => {
                                    body = SoapResponseBody::Services(read_items(
                                        c,
                                        r,
                                        &op,
                                        |_, tag| Ok(tag.local_name() == "Service"),
                                        OnvifService::read,
                                    )?)
                                }
                                "GetProfilesResponse" => {
                                    // Resolve before reading children. Prefixes can be aliases, and
                                    // descendant namespace declarations can shadow this binding.
                                    let version = match r.element_namespace(&op)?.as_deref() {
                                        Some(MEDIA2_NAMESPACE) => MediaProfileVersion::ProfileT,
                                        Some(MEDIA1_NAMESPACE) | None => {
                                            MediaProfileVersion::ProfileS
                                        }
                                        Some(_) => {
                                            r.extension(c, op, f.extension)?;
                                            return Ok(());
                                        }
                                    };
                                    body = SoapResponseBody::Profiles(read_items(
                                        c,
                                        r,
                                        &op,
                                        |r, tag| {
                                            Ok(tag.local_name() == "Profiles"
                                                && in_namespace(r, tag, version.media_namespace())?)
                                        },
                                        |c, r, item| MediaProfile::read(c, r, item, version),
                                    )?);
                                }
                                "GetStreamUriResponse" => {
                                    body = SoapResponseBody::StreamUri(StreamUri::read(c, r, &op)?)
                                }
                                "ContinuousMoveResponse"
                                | "StopResponse"
                                | "GotoPresetResponse" => {
                                    r.extension(c, op, f.extension)?;
                                    body = SoapResponseBody::EmptyOk;
                                }
                                _ => r.extension(c, op, f.extension)?,
                            }
                            Ok(())
                        })
                    })
                },
            )
        })?;
        xml.finish(c, f.token)?;
        if let Some(Fault {
            code,
            subcode,
            reason,
        }) = fault
        {
            return Err(OnvifFormatError::SoapFault {
                code,
                subcode,
                reason,
            });
        }
        Ok(Self { body })
    }
}

const MEDIA1_NAMESPACE: &str = "http://www.onvif.org/ver10/media/wsdl";
const MEDIA2_NAMESPACE: &str = "http://www.onvif.org/ver20/media/wsdl";
const SCHEMA_NAMESPACE: &str = "http://www.onvif.org/ver10/schema";
const SOAP_NAMESPACE: &str = "http://www.w3.org/2003/05/soap-envelope";

// Some devices omit namespace declarations on their unprefixed children.
// A bound name, however, must belong to the expected vocabulary.
fn in_namespace(r: &XmlReader<'_>, tag: &StartTag<'_>, expected: &str) -> OnvifFormatResult<bool> {
    Ok(r.element_namespace(tag)?
        .as_deref()
        .is_none_or(|ns| ns == expected))
}

impl MediaProfileVersion {
    fn media_namespace(self) -> &'static str {
        match self {
            Self::ProfileS => MEDIA1_NAMESPACE,
            Self::ProfileT => MEDIA2_NAMESPACE,
        }
    }

    // Media1 uses tt:Profile. Media2 defines tr2:MediaProfile and tr2:ConfigurationSet.
    fn field_namespace(self) -> &'static str {
        match self {
            Self::ProfileS => SCHEMA_NAMESPACE,
            Self::ProfileT => MEDIA2_NAMESPACE,
        }
    }
}

fn read_items<'a, C: TextCursor<'a>, T>(
    c: &mut C,
    r: &mut XmlReader<'a>,
    op: &StartTag<'a>,
    is_item: impl Fn(&XmlReader<'a>, &StartTag<'a>) -> OnvifFormatResult<bool>,
    mut item: impl FnMut(&mut C, &mut XmlReader<'a>, StartTag<'a>) -> OnvifFormatResult<T>,
) -> OnvifFormatResult<Vec<T>> {
    let f = SoapResponseEnvelope::F;
    let mut items = Vec::new();
    r.children(c, op, f.token, |c, r, tag| -> OnvifFormatResult<()> {
        if is_item(r, &tag)? {
            items.push(r.element(c, f.item, Some(items.len() as u32), tag, &mut item)?);
        } else {
            r.extension(c, tag, f.extension)?;
        }
        Ok(())
    })?;
    Ok(items)
}

impl DeviceInformation {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        op: &StartTag<'a>,
    ) -> OnvifFormatResult<Self> {
        let f = Self::F;
        let doc = SoapResponseEnvelope::F;
        let mut info = Self {
            manufacturer: String::new(),
            model: String::new(),
            firmware_version: String::new(),
            serial_number: String::new(),
            hardware_id: String::new(),
        };
        r.children(c, op, doc.token, |c, r, tag| -> OnvifFormatResult<()> {
            match tag.local_name() {
                "Manufacturer" => info.manufacturer = r.text_field(c, &tag, f.manufacturer)?,
                "Model" => info.model = r.text_field(c, &tag, f.model)?,
                "FirmwareVersion" => {
                    info.firmware_version = r.text_field(c, &tag, f.firmware_version)?
                }
                "SerialNumber" => {
                    info.serial_number = r.redacted_field(c, &tag, f.serial_number)?
                }
                "HardwareId" => info.hardware_id = r.redacted_field(c, &tag, f.hardware_id)?,
                _ => r.extension(c, tag, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(info)
    }
}

impl OnvifService {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        item: StartTag<'a>,
    ) -> OnvifFormatResult<Self> {
        let f = Self::F;
        let doc = SoapResponseEnvelope::F;
        let mut svc = Self {
            namespace: String::new(),
            xaddr: String::new(),
            version_major: None,
            version_minor: None,
        };
        r.children(c, &item, doc.token, |c, r, tag| -> OnvifFormatResult<()> {
            match tag.local_name() {
                "Namespace" => svc.namespace = r.text_field(c, &tag, f.namespace)?,
                "XAddr" => svc.xaddr = r.redacted_field(c, &tag, f.xaddr)?,
                "Version" => {
                    r.children(c, &tag, doc.token, |c, r, v| -> OnvifFormatResult<()> {
                        let (dest, field) = match v.local_name() {
                            "Major" => (&mut svc.version_major, f.version_major),
                            "Minor" => (&mut svc.version_minor, f.version_minor),
                            _ => {
                                r.extension(c, v, doc.extension)?;
                                return Ok(());
                            }
                        };
                        let (raw, value) = r.scalar(c, &v, field)?;
                        *dest = Some(c.try_map_uint_str(field, raw, |_| {
                            let version = value.parse::<u32>().map_err(|_| {
                                OnvifFormatError::InvalidXml("invalid service version component")
                            })?;
                            Ok::<_, OnvifFormatError>((u64::from(version), version))
                        })?);
                        Ok(())
                    })?
                }
                _ => r.extension(c, tag, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(svc)
    }
}

impl MediaProfile {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        item: StartTag<'a>,
        version: MediaProfileVersion,
    ) -> OnvifFormatResult<Self> {
        let f = Self::F;
        let doc = SoapResponseEnvelope::F;
        let mut token = String::new();
        if let Some(attr) = item.attrs.iter().find(|a| a.name == "token") {
            token = c.try_map_redacted_str(f.token, attr.raw, |_| {
                Ok::<_, OnvifFormatError>(attr.value.to_string())
            })?;
        }
        c.computed(f.profile_version, || {
            let name = match version {
                MediaProfileVersion::ProfileS => "Profile S",
                MediaProfileVersion::ProfileT => "Profile T",
            };
            (SyntaxValue::Text(name.into()), None)
        });
        let mut profile = Self {
            token,
            name: String::new(),
            version,
            video_encoding: None,
            audio_encoding: None,
        };
        r.children(c, &item, doc.token, |c, r, tag| -> OnvifFormatResult<()> {
            match (version, tag.local_name()) {
                (_, "Name") if in_namespace(r, &tag, version.field_namespace())? => {
                    profile.name = r.text_field(c, &tag, f.name)?;
                }
                (MediaProfileVersion::ProfileT, "Configurations")
                    if in_namespace(r, &tag, MEDIA2_NAMESPACE)? =>
                {
                    r.children(c, &tag, doc.token, |c, r, encoder| {
                        profile.read_encoder(c, r, encoder)
                    })?;
                }
                (MediaProfileVersion::ProfileS, _) => profile.read_encoder(c, r, tag)?,
                _ => r.extension(c, tag, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(profile)
    }

    fn read_encoder<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        encoder: StartTag<'a>,
    ) -> OnvifFormatResult<()> {
        let doc = SoapResponseEnvelope::F;
        if !in_namespace(r, &encoder, self.version.field_namespace())? {
            r.extension(c, encoder, doc.extension)?;
            return Ok(());
        }
        let (dest, field) = match (self.version, encoder.local_name()) {
            (MediaProfileVersion::ProfileS, "VideoEncoderConfiguration")
            | (MediaProfileVersion::ProfileT, "VideoEncoder") => {
                (&mut self.video_encoding, Self::F.video_encoding)
            }
            (MediaProfileVersion::ProfileS, "AudioEncoderConfiguration")
            | (MediaProfileVersion::ProfileT, "AudioEncoder") => {
                (&mut self.audio_encoding, Self::F.audio_encoding)
            }
            _ => {
                r.extension(c, encoder, doc.extension)?;
                return Ok(());
            }
        };
        r.children(c, &encoder, doc.token, |c, r, tag| {
            // The encoder types are defined by tt. Some Media2 devices also
            // qualify their Encoding children with the service namespace.
            if tag.local_name() == "Encoding"
                && r.element_namespace(&tag)?
                    .as_deref()
                    .is_none_or(|ns| ns == SCHEMA_NAMESPACE || ns == self.version.field_namespace())
            {
                // Look up the XML value while retaining its original entity spellings.
                let (raw, value) = r.scalar(c, &tag, field)?;
                c.try_map_token(field, raw, &value, |_| Ok::<_, OnvifFormatError>(()))?;
                *dest = Some(value);
            } else {
                r.extension(c, tag, doc.extension)?;
            }
            Ok(())
        })
    }
}

impl StreamUri {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        op: &StartTag<'a>,
    ) -> OnvifFormatResult<Self> {
        let doc = SoapResponseEnvelope::F;
        let mut uri = String::new();
        r.children(c, op, doc.token, |c, r, tag| -> OnvifFormatResult<()> {
            match tag.local_name() {
                "Uri" => uri = r.redacted_field(c, &tag, Self::F.uri)?,
                "MediaUri" => {
                    r.children(c, &tag, doc.token, |c, r, field| -> OnvifFormatResult<()> {
                        if field.local_name() == "Uri" {
                            uri = r.redacted_field(c, &field, Self::F.uri)?;
                        } else {
                            r.extension(c, field, doc.extension)?;
                        }
                        Ok(())
                    })?
                }
                _ => r.extension(c, tag, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(Self { uri })
    }
}

wire_codec::value_table! {
    SoapFaultCode, "soap.fault_code", media_standards::SOAP_1_2_PART1, "5.4.6",
    [
        (Text("DataEncodingUnknown"), Assigned, "DataEncodingUnknown", "The node does not support the requested data encoding."),
        (Text("MustUnderstand"), Assigned, "MustUnderstand", "A mandatory header targeted at the node was not understood."),
        (Text("Receiver"), Assigned, "Receiver", "The receiver could not process the message for reasons outside its contents."),
        (Text("Sender"), Assigned, "Sender", "The message is malformed or lacks information needed for processing."),
        (Text("VersionMismatch"), Assigned, "VersionMismatch", "The envelope element has the wrong name or namespace."),
    ]
}

#[derive(Default, WireSchema)]
#[wire(spec=media_standards::SOAP_1_2_PART1,syntax="5.4")]
#[wire_scope(translation, doc = "An additional localized SOAP fault reason.")]
struct Fault {
    /// Top-level fault QName, keyed by local name in the SOAP 1.2 envelope namespace.
    #[wire(values = SoapFaultCode)]
    code: String,
    /// Application-specific QName interpreted under its namespace and parent fault code.
    #[wire(domain = Contextual)]
    subcode: Option<String>,
    /// Human-readable text explaining the fault.
    #[wire(domain = Text)]
    reason: String,
}

impl Fault {
    fn read<'a>(
        c: &mut impl TextCursor<'a>,
        r: &mut XmlReader<'a>,
        op: StartTag<'a>,
    ) -> OnvifFormatResult<Self> {
        let doc = SoapResponseEnvelope::F;
        let f = Self::F;
        let mut fault = Self::default();
        let mut reason_count = 0;
        r.children(c, &op, doc.token, |c, r, tag| -> OnvifFormatResult<()> {
            match tag.local_name() {
                "Code" => {
                    r.children(c, &tag, doc.token, |c, r, part| -> OnvifFormatResult<()> {
                        match part.local_name() {
                            "Value" => fault.code = r.redacted_field(c, &part, f.code)?,
                            "Subcode" => r.children(
                                c,
                                &part,
                                doc.token,
                                |c, r, sub| -> OnvifFormatResult<()> {
                                    if sub.local_name() == "Value" {
                                        fault.subcode = Some(r.redacted_field(c, &sub, f.subcode)?);
                                    } else {
                                        r.extension(c, sub, doc.extension)?;
                                    }
                                    Ok(())
                                },
                            )?,
                            _ => r.extension(c, part, doc.extension)?,
                        }
                        Ok(())
                    })?
                }
                "Reason" if in_namespace(r, &tag, SOAP_NAMESPACE)? => {
                    r.children(c, &tag, doc.token, |c, r, text| -> OnvifFormatResult<()> {
                        if text.local_name() != "Text" || !in_namespace(r, &text, SOAP_NAMESPACE)? {
                            r.extension(c, text, doc.extension)?;
                            return Ok(());
                        }
                        // SOAP 1.2 §5.4.2 permits several languages. With no preferred
                        // locale, return the first text and keep fault.reason unique.
                        if reason_count == 0 {
                            fault.reason = r.redacted_field(c, &text, f.reason)?;
                        } else {
                            r.element(
                                c,
                                f.translation,
                                Some(reason_count - 1),
                                text,
                                |c, r, text| -> OnvifFormatResult<()> {
                                    r.redacted_field(c, &text, f.reason)?;
                                    Ok(())
                                },
                            )?;
                        }
                        reason_count += 1;
                        Ok(())
                    })?
                }
                _ => r.extension(c, tag, doc.extension)?,
            }
            Ok(())
        })?;
        Ok(fault)
    }
}
