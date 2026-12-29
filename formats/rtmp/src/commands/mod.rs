use std::collections::HashMap;

use amf_formats::AmfComplexObject;
use either::Either;
use num::ToPrimitive;
use wire_codec::WireSchema;

use crate::chunk::errors::ChunkMessageError;

pub mod consts;
pub mod errors;
pub mod reader;
mod status;
pub mod writer;

pub use status::{RtmpStatusCode, RtmpStatusLevel};

/// Only exact, in-range AMF numbers identify a pending integer transaction.
/// The original number remains available on the decoded RPC.
pub fn transaction_key(id: f64) -> Option<u64> {
    id.to_u64().filter(|&key| key as f64 == id)
}

/// The [audio|video]FourCcInfoMap properties are designed to enable setting capability flags
/// for each supported codec in the context of E-RTMP streaming.
/// A FourCC key is a four-character code used to specify a video or audio codec.
/// The names of the object properties are strings that correspond to these FourCC keys.
/// Each object property holds a numeric value that represents a set of capability flags.
/// These flags can be combined using a Bitwise OR operation.
/// Capability flags define specific functionalities, such as the ability to decode, encode, or forward.
/// A FourCC key set to the wildcard character "*" acts as a catch-all for any codec.
/// When this wildcard key exists, it overrides the flags set on properties for specific codecs.
/// For example, if the flag for the "*" property is set to FourCcInfoMask.CanForward,
/// all codecs will be forwarded regardless of individual flags set on their specific properties.
pub mod four_cc_info_mask {
    pub const CAN_DECODE: u8 = 0x01;
    pub const CAN_ENCODE: u8 = 0x02;
    pub const CAN_FORWARD: u8 = 0x04;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct FourCCInfo {
    pub can_decode: bool,
    pub can_encode: bool,
    pub can_forward: bool,
}

impl From<u8> for FourCCInfo {
    fn from(value: u8) -> Self {
        Self {
            can_decode: (value & four_cc_info_mask::CAN_DECODE) == four_cc_info_mask::CAN_DECODE,
            can_encode: (value & four_cc_info_mask::CAN_ENCODE) == four_cc_info_mask::CAN_ENCODE,
            can_forward: (value & four_cc_info_mask::CAN_FORWARD) == four_cc_info_mask::CAN_FORWARD,
        }
    }
}

impl From<FourCCInfo> for u8 {
    fn from(value: FourCCInfo) -> Self {
        (if value.can_decode {
            four_cc_info_mask::CAN_DECODE
        } else {
            0
        } | if value.can_encode {
            four_cc_info_mask::CAN_ENCODE
        } else {
            0
        } | if value.can_forward {
            four_cc_info_mask::CAN_FORWARD
        } else {
            0
        })
    }
}

///
/// The value represents capability flags which can be combined via a Bitwise OR to indicate
/// which extended set of capabilities (i.e., beyond the legacy [RTMP] specification) are supported via E-RTMP.
/// See enum CapsExMask for the enumerated values representing the assigned bits.
/// If the extended capabilities are expressed elsewhere they will not appear here
/// (e.g., FourCC, HDR or VideoPacketType.Metadata support is not expressed in this property).
/// When a specific flag is encountered:
///   - The implementation might fully handle the feature by applying the appropriate logic.
///   - Alternatively, if full support is not available, the implementation can still parse the bitstream correctly,
///     ensuring graceful degradation.
///
/// This allows continued operation, even with reduced functionality.
pub mod caps_ex_mask {
    pub const RECONNECT: u8 = 0x01; // Support for reconnection
    pub const MULTI_TRACK: u8 = 0x02; // Support for multitrack
    pub const MOD_EX: u8 = 0x04; // Can parse ModEx signal
    pub const TIMESTAMP_NANO_OFFSET: u8 = 0x08; // Support for nano offset
}

#[derive(Debug, Default, Clone, Copy)]
pub struct CapsExInfo {
    pub support_reconnect: bool,
    pub support_mod_ex: bool,
    pub support_multi_track: bool,
    pub support_timestamp_nano: bool,
}

impl From<u8> for CapsExInfo {
    fn from(value: u8) -> Self {
        Self {
            support_reconnect: (value & caps_ex_mask::RECONNECT) == caps_ex_mask::RECONNECT,
            support_mod_ex: (value & caps_ex_mask::MOD_EX) == caps_ex_mask::MOD_EX,
            support_multi_track: (value & caps_ex_mask::MULTI_TRACK) == caps_ex_mask::MULTI_TRACK,
            support_timestamp_nano: (value & caps_ex_mask::TIMESTAMP_NANO_OFFSET)
                == caps_ex_mask::TIMESTAMP_NANO_OFFSET,
        }
    }
}

impl From<CapsExInfo> for u8 {
    fn from(value: CapsExInfo) -> Self {
        (if value.support_reconnect {
            caps_ex_mask::RECONNECT
        } else {
            0
        } | if value.support_mod_ex {
            caps_ex_mask::MOD_EX
        } else {
            0
        } | if value.support_multi_track {
            caps_ex_mask::MULTI_TRACK
        } else {
            0
        } | if value.support_timestamp_nano {
            caps_ex_mask::TIMESTAMP_NANO_OFFSET
        } else {
            0
        })
    }
}

// @see: 7.2.1.1. connect
#[derive(Debug, Clone, Default)]
pub struct ConnectCommandRequestObject {
    pub app: String,
    pub flash_version: String,
    pub swf_url: String,
    pub tc_url: String,
    pub fpad: bool,
    pub audio_codecs: u16,
    pub video_codecs: u16,
    pub video_function: u16,
    pub page_url: String,
    pub object_encoding: amf_formats::Version,
    pub enhanced: EnhancedRtmpCapabilities,
}

/// E-RTMP advertises the same properties in connect and in the server's
/// _result. An explicit, even empty, per-media map overrides fourCcList.
#[derive(Debug, Clone, Default)]
pub struct EnhancedRtmpCapabilities {
    pub caps_ex_info: Option<CapsExInfo>,
    pub four_cc_list: Option<Vec<String>>,
    pub video_four_cc_info: Option<HashMap<String, FourCCInfo>>,
    pub audio_four_cc_info: Option<HashMap<String, FourCCInfo>>,
}

impl EnhancedRtmpCapabilities {
    pub fn for_codecs(caps: CapsExInfo, flags: FourCCInfo, video: &[&str], audio: &[&str]) -> Self {
        let map = |codecs: &[&str]| codecs.iter().map(|cc| ((*cc).to_owned(), flags)).collect();
        Self {
            caps_ex_info: Some(caps),
            four_cc_list: Some(
                video
                    .iter()
                    .chain(audio)
                    .map(|cc| (*cc).to_owned())
                    .collect(),
            ),
            video_four_cc_info: Some(map(video)),
            audio_four_cc_info: Some(map(audio)),
        }
    }

    pub fn advertised(&self) -> bool {
        self.caps_ex_info.is_some()
            || self.four_cc_list.is_some()
            || self.audio_four_cc_info.is_some()
            || self.video_four_cc_info.is_some()
    }

    pub fn supports_nano_offsets(&self) -> bool {
        self.caps_ex_info
            .is_some_and(|caps| caps.support_mod_ex && caps.support_timestamp_nano)
    }

    pub fn accepts_audio(&self, cc: &str) -> bool {
        self.accepts(cc, self.audio_four_cc_info.as_ref())
    }

    pub fn accepts_video(&self, cc: &str) -> bool {
        self.accepts(cc, self.video_four_cc_info.as_ref())
    }

    fn accepts(&self, cc: &str, map: Option<&HashMap<String, FourCCInfo>>) -> bool {
        if let Some(map) = map {
            return map
                .get("*")
                .or_else(|| map.get(cc))
                .is_some_and(|info| info.can_decode || info.can_forward);
        }
        self.four_cc_list
            .as_ref()
            .is_some_and(|list| list.iter().any(|v| v == cc || v == "*"))
    }

    fn from_fields(fields: &HashMap<String, amf_formats::Value>) -> Self {
        // Inspect the known low bits of integral masks. A saturating float
        // cast could otherwise turn a future high bit into every capability.
        let mask = |value: f64| {
            let bits = value as u32;
            (f64::from(bits) == value).then_some(bits as u8)
        };
        let info = |key: &str| {
            fields.get(key)?;
            let mut result = HashMap::new();
            if let Some(pairs) = fields.extract_object_field(key) {
                for (name, value) in pairs {
                    let flags = value.try_as_f64().and_then(mask).unwrap_or(0);
                    result.insert(name, FourCCInfo::from(flags));
                }
            }
            Some(result)
        };
        Self {
            caps_ex_info: fields
                .extract_number_field("capsEx")
                .and_then(mask)
                .map(Into::into),
            four_cc_list: fields
                .extract_array_field("fourCcList")
                .and_then(|values| values.map(|v| v.try_as_str().map(str::to_owned)).collect()),
            video_four_cc_info: info("videoFourCcInfoMap"),
            audio_four_cc_info: info("audioFourCcInfoMap"),
        }
    }

    pub(crate) fn insert_into(
        self,
        map: &mut HashMap<String, amf_formats::Value>,
        version: amf_formats::Version,
    ) {
        if let Some(caps) = self.caps_ex_info {
            map.insert(
                "capsEx".into(),
                amf_formats::number(u8::from(caps), version),
            );
        }
        if let Some(four_cc_list) = self.four_cc_list {
            let arr_val = match version {
                amf_formats::Version::Amf0 => {
                    amf_formats::Value::AMF0Value(amf_formats::amf0::Value::StrictArray(
                        four_cc_list
                            .into_iter()
                            .map(amf_formats::amf0::string)
                            .collect(),
                    ))
                }
                amf_formats::Version::Amf3 => {
                    amf_formats::Value::AMF3Value(amf_formats::amf3::Value::Array {
                        assoc_entries: Vec::new(),
                        dense_entries: four_cc_list
                            .into_iter()
                            .map(amf_formats::amf3::string)
                            .collect(),
                    })
                }
            };
            map.insert("fourCcList".into(), arr_val);
        }
        let encode_four_cc_map = |info_map: HashMap<String, FourCCInfo>| -> amf_formats::Value {
            match version {
                amf_formats::Version::Amf0 => {
                    amf_formats::Value::AMF0Value(amf_formats::amf0::Value::Object {
                        name: None,
                        entries: info_map
                            .into_iter()
                            .map(|(k, v)| (k, amf_formats::amf0::number(u8::from(v))))
                            .collect(),
                    })
                }
                amf_formats::Version::Amf3 => {
                    amf_formats::Value::AMF3Value(amf_formats::amf3::Value::Object {
                        name: None,
                        sealed_fields_count: 0,
                        entries: info_map
                            .into_iter()
                            .map(|(k, v)| (k, amf_formats::amf3::number(u8::from(v))))
                            .collect(),
                    })
                }
            }
        };
        if let Some(v_map) = self.video_four_cc_info {
            map.insert("videoFourCcInfoMap".into(), encode_four_cc_map(v_map));
        }
        if let Some(a_map) = self.audio_four_cc_info {
            map.insert("audioFourCcInfoMap".into(), encode_four_cc_map(a_map));
        }
    }
}

impl TryFrom<HashMap<String, amf_formats::Value>> for ConnectCommandRequestObject {
    type Error = ChunkMessageError;
    fn try_from(value: HashMap<String, amf_formats::Value>) -> Result<Self, Self::Error> {
        let command_object = ConnectCommandRequestObject {
            app: value
                .extract_string_field("app")
                .unwrap_or("default".into()),
            flash_version: value
                .extract_string_field("flashver")
                .unwrap_or("default".into()),
            swf_url: value
                .extract_string_field("swfUrl")
                .unwrap_or("default".into()),
            tc_url: value
                .extract_string_field("tcUrl")
                .unwrap_or("default".into()),
            fpad: value.extract_bool_field("fpad").unwrap_or(false),
            audio_codecs: value
                .extract_number_field("audioCodecs")
                .unwrap_or(0.into()) as u16,
            video_codecs: value
                .extract_number_field("videoCodecs")
                .unwrap_or(0.into()) as u16,
            video_function: value
                .extract_number_field("videoFunction")
                .unwrap_or(0.into()) as u16,
            page_url: value
                .extract_string_field("pageUrl")
                .unwrap_or("default".into()),
            object_encoding: match value
                .extract_number_field("objectEncoding")
                .unwrap_or((amf_formats::Version::Amf0 as u8).into())
                as u8
            {
                0 => amf_formats::Version::Amf0,
                3 => amf_formats::Version::Amf3,
                v => return Err(ChunkMessageError::UnknownAmfVersion(v)),
            },
            enhanced: EnhancedRtmpCapabilities::from_fields(&value),
        };

        Ok(command_object)
    }
}

impl From<ConnectCommandRequestObject> for HashMap<String, amf_formats::Value> {
    fn from(value: ConnectCommandRequestObject) -> Self {
        let mut map: HashMap<String, amf_formats::Value> = HashMap::new();
        let version = value.object_encoding;
        map.insert("app".into(), amf_formats::string(value.app, version));
        map.insert(
            "flashver".into(),
            amf_formats::string(value.flash_version, version),
        );
        map.insert("swfUrl".into(), amf_formats::string(value.swf_url, version));
        map.insert("tcUrl".into(), amf_formats::string(value.tc_url, version));
        map.insert("fpad".into(), amf_formats::bool(value.fpad, version));
        map.insert(
            "audioCodecs".into(),
            amf_formats::number(value.audio_codecs, version),
        );
        map.insert(
            "videoCodecs".into(),
            amf_formats::number(value.video_codecs, version),
        );
        map.insert(
            "videoFunction".into(),
            amf_formats::number(value.video_function, version),
        );
        map.insert(
            "pageUrl".into(),
            amf_formats::string(value.page_url, version),
        );
        map.insert(
            "objectEncoding".into(),
            amf_formats::number::<u8>(
                match value.object_encoding {
                    amf_formats::Version::Amf0 => 0,
                    amf_formats::Version::Amf3 => 3,
                },
                version,
            ),
        );
        value.enhanced.insert_into(&mut map, version);
        map
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.1")]
pub struct ConnectCommandRequest {
    /// AMF string command name identifying a NetConnection connect request ("connect").
    #[wire(domain = Fixed)]
    pub command_name: String, // "connect"
    /// AMF numeric transaction ID for the connect request, fixed at 1.
    #[wire(domain = Fixed)]
    pub transaction_id: u8, // always 1
    /// AMF object carrying client connection properties such as app, tcUrl, flashVer, codec masks, objectEncoding, and E-RTMP capabilities.
    #[wire(domain = Structure)]
    pub command_object: ConnectCommandRequestObject,
    /// Optional trailing AMF object containing application-specific user arguments for connect.
    #[wire(domain = Structure)]
    pub optional_user_arguments: Option<HashMap<String, amf_formats::Value>>,
}

impl ConnectCommandRequest {
    pub fn new(command_object: ConnectCommandRequestObject) -> Self {
        Self {
            command_name: consts::c2s_command_names::CONNECT.to_owned(),
            transaction_id: 1,
            command_object,
            optional_user_arguments: None,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.1")]
pub struct ConnectCommandResponse {
    // command_name: String, // "_result" or "_error"
    /// Outcome derived from the AMF response command name ("_result" for true, "_error" for false).
    #[wire(domain = Flag)]
    pub success: bool,
    /// Transaction ID of the client's connect request, specified as 1 by RTMP.
    #[wire(domain = Fixed)]
    pub transaction_id: u8, // always 1
    /// Optional AMF object conveying server properties such as fmsVer and capabilities.
    #[wire(domain = Structure)]
    pub properties: Option<HashMap<String, amf_formats::Value>>,
    /// Optional AMF object or value conveying connection status details such as level, code, and description.
    #[wire(domain = Structure)]
    pub information: Option<Either<amf_formats::Value, HashMap<String, amf_formats::Value>>>,
}

impl ConnectCommandResponse {
    /// Servers may put enhancement fields in either AMF object. Prefer
    /// explicit command properties when both declare the same field.
    pub fn into_enhanced(self) -> EnhancedRtmpCapabilities {
        let mut fields = match self.information {
            Some(Either::Right(map)) => map,
            // A non-object status value carries no capability properties.
            Some(Either::Left(value)) => match value.try_into_pairs() {
                Ok(pairs) => pairs.collect(),
                Err(_) => HashMap::new(),
            },
            None => HashMap::new(),
        };
        if let Some(properties) = self.properties {
            fields.extend(properties);
        }
        EnhancedRtmpCapabilities::from_fields(&fields)
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.2")]
pub struct CallCommandRequest {
    /// AMF string name of the remote procedure invoked on the peer (e.g., releaseStream, FCPublish, or custom RPC).
    #[wire(domain = Text)]
    pub procedure_name: String,
    /// AMF numeric transaction identifier correlating an RPC request with its response, or 0 when no reply is expected.
    #[wire(domain = Identifier)]
    pub transaction_id: f64,
    /// Optional AMF object carrying command-level metadata for the remote call, or null if omitted.
    #[wire(domain = Structure)]
    pub command_object: Option<HashMap<String, amf_formats::Value>>,
    /// Optional trailing AMF value or object supplying procedure-specific call arguments.
    #[wire(domain = Structure)]
    pub optional_arguments: Option<Either<amf_formats::Value, HashMap<String, amf_formats::Value>>>,
}

// Other response strings name application methods and remain open-ended.
wire_codec::value_table! {
    CallResponseName, "rtmp.call_response_name", media_standards::ADOBE_RTMP, "7.2",
    [
        (Text(consts::s2c_command_names::ERROR), Assigned, "Error", "The call failed."),
        (Text(consts::s2c_command_names::RESULT), Assigned, "Result", "The call succeeded."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.2")]
pub struct CallCommandResponse {
    /// AMF string response command name (typically "_result", "_error", or a server-invoked callback name).
    #[wire(values = CallResponseName)]
    pub command_name: String,
    /// AMF numeric transaction identifier echoing the corresponding call request.
    #[wire(domain = Identifier)]
    pub transaction_id: f64,
    /// Optional AMF object carrying command-level response properties, or null if omitted.
    #[wire(domain = Structure)]
    pub command_object: Option<HashMap<String, amf_formats::Value>>,
    /// Optional AMF object carrying the return payload or error details of the remote procedure call.
    #[wire(domain = Structure)]
    pub response: Option<HashMap<String, amf_formats::Value>>,
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.3")]
pub struct CreateStreamCommandRequest {
    /// AMF string command name requesting allocation of a logical message stream ("createStream").
    #[wire(domain = Fixed)]
    pub command_name: String, // "createStream"
    /// AMF numeric transaction identifier used to match the server's createStream response.
    #[wire(domain = Identifier)]
    pub transaction_id: f64,
    /// Optional AMF object with command properties, or null when unused.
    #[wire(domain = Structure)]
    pub command_object: Option<HashMap<String, amf_formats::Value>>,
}

impl CreateStreamCommandRequest {
    pub fn new(transaction_id: f64) -> Self {
        Self {
            command_name: consts::c2s_command_names::CREATE_STREAM.to_owned(),
            transaction_id,
            command_object: None,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.1.3")]
pub struct CreateStreamCommandResponse {
    // command_name: String, // "_result" or "_error"
    /// Outcome derived from the AMF response command name ("_result" for true, "_error" for false).
    #[wire(domain = Flag)]
    pub success: bool,
    /// AMF numeric transaction identifier echoing the client's createStream request.
    #[wire(domain = Identifier)]
    pub transaction_id: f64,
    /// Optional AMF object carrying command response metadata, or null if omitted.
    #[wire(domain = Structure)]
    pub command_object: Option<HashMap<String, amf_formats::Value>>,
    /// AMF numeric message stream ID allocated by the server on _result, or 0 when omitted on _error.
    #[wire(domain = Identifier)]
    pub stream_id: f64,
}

#[derive(WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2")]
pub struct OnStatusCommand {
    /// AMF string command name for asynchronous server status notifications ("onStatus").
    #[wire(domain = Fixed)]
    pub command_name: String, // "onStatus"
    /// AMF numeric transaction identifier for onStatus notifications (always 0).
    #[wire(domain = Fixed)]
    pub transaction_id: u8, // 0
    // command_object is null
    /// AMF object describing the status event, required to contain at least level ("warning", "status", or "error") and code.
    #[wire(domain = Structure)]
    pub info_object: HashMap<String, amf_formats::Value>, // at least: level, code, description
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.1")]
pub struct PlayCommand {
    /// AMF string command name initiating stream playback ("play").
    #[wire(domain = Fixed)]
    _command_name: String, // "play"
    /// AMF numeric transaction identifier for play commands (0, as no RPC response is sent).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF string identifying the live or recorded stream to play.
    #[wire(domain = Text)]
    pub stream_name: String,
    /// AMF numeric playback start position in seconds (-2 tries live then recorded, -1 live only, >= 0 recorded offset).
    #[wire(domain = Numeric, unit = "s")]
    pub start: i64, // default to -2
    /// Duration in seconds. Negative values (default -1) play to the end. Zero requests one recorded frame at a nonnegative start.
    #[wire(domain = Numeric, unit = "s")]
    pub duration: i64, // default to -1
    /// True clears the playlist before playback. False appends the stream to the playlist.
    #[wire(domain = Flag)]
    pub reset: Option<bool>,
}

impl PlayCommand {
    pub fn new(stream_name: impl Into<String>, start: i64, duration: i64, reset: bool) -> Self {
        Self {
            _command_name: consts::c2s_command_names::PLAY.to_owned(),
            _transaction_id: 0,
            stream_name: stream_name.into(),
            start,
            duration,
            reset: Some(reset),
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.2")]
pub struct Play2Command {
    /// AMF string command name requesting adaptive bitrate stream switching ("play2").
    #[wire(domain = Fixed)]
    _command_name: String, // "play2"
    /// AMF numeric transaction identifier for play2 commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF object containing NetStreamPlayOptions parameters such as streamName, oldStreamName, start, len, and transition.
    #[wire(domain = Structure)]
    pub parameters: HashMap<String, amf_formats::Value>,
}

impl Play2Command {
    pub fn new(parameters: HashMap<String, amf_formats::Value>) -> Self {
        Self {
            _command_name: consts::c2s_command_names::PLAY2.to_owned(),
            _transaction_id: 0,
            parameters,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.3")]
pub struct DeleteStreamCommand {
    /// AMF string command name requesting destruction of a logical NetStream ("deleteStream").
    #[wire(domain = Fixed)]
    _command_name: String, // "deleteStream"
    /// AMF numeric transaction identifier for deleteStream commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF numeric message stream ID of the NetStream to delete.
    #[wire(domain = Identifier)]
    pub stream_id: f64,
}

impl DeleteStreamCommand {
    pub fn new(stream_id: f64) -> Self {
        Self {
            _command_name: consts::c2s_command_names::DELETE_STREAM.to_owned(),
            _transaction_id: 0,
            stream_id,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.4")]
pub struct ReceiveAudioCommand {
    /// AMF string command name toggling audio delivery on a NetStream ("receiveAudio").
    #[wire(domain = Fixed)]
    _command_name: String, // "receiveAudio"
    /// AMF numeric transaction identifier for receiveAudio commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF boolean requesting the server to send audio packets (true) or suppress them (false).
    #[wire(domain = Flag)]
    pub bool_flag: bool,
}

impl ReceiveAudioCommand {
    pub fn new(bool_flag: bool) -> Self {
        Self {
            _command_name: consts::c2s_command_names::RECEIVE_AUDIO.to_owned(),
            _transaction_id: 0,
            bool_flag,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.5")]
pub struct ReceiveVideoCommand {
    /// AMF string command name toggling video delivery on a NetStream ("receiveVideo").
    #[wire(domain = Fixed)]
    _command_name: String, // "receiveVideo"
    /// AMF numeric transaction identifier for receiveVideo commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF boolean requesting the server to send video packets (true) or suppress them (false).
    #[wire(domain = Flag)]
    pub bool_flag: bool,
}

impl ReceiveVideoCommand {
    pub fn new(bool_flag: bool) -> Self {
        Self {
            _command_name: consts::c2s_command_names::RECEIVE_VIDEO.to_owned(),
            _transaction_id: 0,
            bool_flag,
        }
    }
}

wire_codec::value_table! {
    PublishingType, "rtmp.publishing_type", media_standards::ADOBE_RTMP, "7.2.2.6",
    [
        (Text(PublishCommand::APPEND), Assigned, "Append", "Append to the recording, creating it if absent."),
        (Text(PublishCommand::LIVE), Assigned, "Live", "Publish without recording the stream."),
        (Text(PublishCommand::RECORD), Assigned, "Record", "Record the stream, replacing an existing recording."),
    ]
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.6")]
pub struct PublishCommand {
    /// AMF string command name registering a client-to-server media stream ("publish").
    #[wire(domain = Fixed)]
    _command_name: String, // "publish"
    /// AMF numeric transaction identifier for publish commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF string stream key under which the client publishes media.
    #[wire(domain = Text)]
    pub publishing_name: String, // stream name
    /// AMF string publish mode specifying how the server handles the stream ("live", "record", or "append").
    #[wire(values = PublishingType)]
    pub publishing_type: String, // "live", "record", "append"
}

impl PublishCommand {
    const APPEND: &'static str = "append";
    const LIVE: &'static str = "live";
    const RECORD: &'static str = "record";

    pub fn new(publishing_name: impl Into<String>, publishing_type: impl Into<String>) -> Self {
        Self {
            _command_name: consts::c2s_command_names::PUBLISH.to_owned(),
            _transaction_id: 0,
            publishing_name: publishing_name.into(),
            publishing_type: publishing_type.into(),
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.7")]
pub struct SeekCommand {
    /// AMF string command name repositioning playback within a stream ("seek").
    #[wire(domain = Fixed)]
    _command_name: String, // "seek"
    /// AMF numeric transaction identifier for seek commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF numeric target playback offset from the start of the stream in milliseconds.
    #[wire(domain = Numeric, unit = "ms")]
    pub milliseconds: u64,
}

impl SeekCommand {
    pub fn new(milliseconds: u64) -> Self {
        Self {
            _command_name: consts::c2s_command_names::SEEK.to_owned(),
            _transaction_id: 0,
            milliseconds,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2.2.8")]
pub struct PauseCommand {
    /// AMF string command name pausing or resuming stream playback ("pause").
    #[wire(domain = Fixed)]
    _command_name: String, // "pause"
    /// AMF numeric transaction identifier for pause commands (0).
    #[wire(domain = Fixed)]
    _transaction_id: u8, // 0
    // command_object is null
    /// AMF boolean selecting pause (true) or resume (false).
    #[wire(domain = Flag)]
    pub pause_flag: bool, // pause or unpause
    /// AMF numeric stream timestamp in milliseconds at which playback is paused or resumed.
    #[wire(domain = Numeric, unit = "ms")]
    pub milliseconds: u64,
}

impl PauseCommand {
    pub fn new(pause_flag: bool, milliseconds: u64) -> Self {
        Self {
            _command_name: consts::c2s_command_names::PAUSE.to_owned(),
            _transaction_id: 0,
            pause_flag,
            milliseconds,
        }
    }
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2")]
pub enum RtmpC2SCommands {
    Connect(ConnectCommandRequest),
    Call(CallCommandRequest),
    CreateStream(CreateStreamCommandRequest),
    Play(PlayCommand),
    Play2(Play2Command),
    DeleteStream(DeleteStreamCommand),
    ReceiveAudio(ReceiveAudioCommand),
    ReceiveVideo(ReceiveVideoCommand),
    Publish(PublishCommand),
    Seek(SeekCommand),
    Pause(PauseCommand),
}

#[derive(Debug, WireSchema)]
#[wire(spec = media_standards::ADOBE_RTMP, syntax = "7.2")]
pub enum RtmpS2CCommands {
    Connect(ConnectCommandResponse),
    Call(CallCommandResponse),
    CreateStream(CreateStreamCommandResponse),
    OnStatus(OnStatusCommand),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtmpS2CCommandsType {
    Connect,
    Call,
    CreateStream,
    OnStatus,
}
