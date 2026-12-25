//! Wire values shared by connect replies, RPC errors and onStatus.
use std::{collections::HashMap, fmt};

use amf_formats::Value;

use super::{CallCommandResponse, OnStatusCommand};

// Keep parsing and encoding on one list. Only exact wire values become
// printable statuses. Vendor extensions stay in the original AMF object.
macro_rules! status_enum {
    ($name:ident { $($variant:ident => $wire:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn from_wire(value: &str) -> Option<Self> {
                match value {
                    $($wire => Some(Self::$variant),)+
                    _ => None,
                }
            }

            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $wire,)+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

status_enum!(RtmpStatusLevel {
    Status => "status",
    Warning => "warning",
    Error => "error",
});

status_enum!(RtmpStatusCode {
    CallFailed => "NetConnection.Call.Failed",
    ConnectSuccess => "NetConnection.Connect.Success",
    ConnectAppShutdown => "NetConnection.Connect.AppShutdown",
    ConnectFailed => "NetConnection.Connect.Failed",
    ConnectRejected => "NetConnection.Connect.Rejected",
    ConnectClosed => "NetConnection.Connect.Closed",
    ConnectReconnectRequest => "NetConnection.Connect.ReconnectRequest",
    ProxyNotResponding => "NetConnection.Proxy.NotResponding",
    StreamFailed => "NetStream.Failed",
    CreateFailed => "NetStream.Create.Failed",
    DeleteStreamSuccess => "NetStream.DeleteStream.Success",
    PlayReset => "NetStream.Play.Reset",
    PlayStart => "NetStream.Play.Start",
    PlayStop => "NetStream.Play.Stop",
    PlayComplete => "NetStream.Play.Complete",
    PlayUnpublishNotify => "NetStream.Play.UnpublishNotify",
    PlayStreamNotFound => "NetStream.Play.StreamNotFound",
    PlayBusy => "NetStream.Play.Busy",
    PlayFailed => "NetStream.Play.Failed",
    PlayRejected => "NetStream.Play.Rejected",
    PublishStart => "NetStream.Publish.Start",
    PublishBadName => "NetStream.Publish.BadName",
    PublishBusy => "NetStream.Publish.Busy",
    PublishRejected => "NetStream.Publish.Rejected",
    PublishFailed => "NetStream.Publish.Failed",
    PauseNotify => "NetStream.Pause.Notify",
    UnpauseNotify => "NetStream.Unpause.Notify",
    SeekFailed => "NetStream.Seek.Failed",
});

fn raw_code(fields: &HashMap<String, Value>) -> Option<&str> {
    fields.get("code")?.try_as_str()
}

impl CallCommandResponse {
    pub fn status_code(&self) -> Option<RtmpStatusCode> {
        raw_code(self.response.as_ref()?).and_then(RtmpStatusCode::from_wire)
    }
}

// Response objects can contain descriptions and URLs supplied by the peer.
impl fmt::Debug for CallCommandResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CallCommandResponse")
            .field("transaction_id", &self.transaction_id)
            .field("code", &self.status_code())
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for OnStatusCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnStatusCommand")
            .field("transaction_id", &self.transaction_id)
            .field("level", &self.level())
            .field("code", &self.code())
            .finish_non_exhaustive()
    }
}

impl OnStatusCommand {
    pub fn level(&self) -> Option<RtmpStatusLevel> {
        RtmpStatusLevel::from_wire(self.info_object.get("level")?.try_as_str()?)
    }

    pub fn code(&self) -> Option<RtmpStatusCode> {
        raw_code(&self.info_object).and_then(RtmpStatusCode::from_wire)
    }

    /// Includes vendor-defined publish codes without exposing their contents.
    pub fn is_publish_status(&self) -> bool {
        raw_code(&self.info_object).is_some_and(|s| s.starts_with("NetStream.Publish."))
    }
}

#[cfg(test)]
mod tests {
    use amf_formats::{Version, string};
    use wire_codec::{WireDecodeWith, WireEncodeWith};

    use super::*;

    #[test]
    fn rpc_status_requires_an_exact_code_in_the_response_object() {
        for (raw, expected) in [
            (
                "NetStream.Publish.BadName",
                Some(RtmpStatusCode::PublishBadName),
            ),
            ("NetStream.Publish.BadName?token=PRIVATE", None),
            ("netstream.publish.badname", None),
        ] {
            let version = Version::Amf0;
            let call = CallCommandResponse {
                command_name: "_error".into(),
                transaction_id: 2.0,
                command_object: Some(
                    [("code".into(), string("NetStream.Publish.Busy", version))].into(),
                ),
                response: Some(
                    [
                        ("code".into(), string(raw, version)),
                        ("description".into(), string("PRIVATE", version)),
                    ]
                    .into(),
                ),
            };
            let bytes = call.encode_with_to_bytes(version).unwrap();
            let reply = CallCommandResponse::decode_with_exact(bytes, version).unwrap();
            assert_eq!(reply.status_code(), expected);
            assert!(!format!("{reply:?}").contains("PRIVATE"));
        }
    }
}
