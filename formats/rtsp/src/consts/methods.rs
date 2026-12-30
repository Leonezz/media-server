//! RTSP 1.0 methods (RFC 2326 §10) and RTSP 2.0 methods (RFC 7826 Table 7).

use std::{fmt, str::FromStr};

use wire_codec::{InspectValues, RefRole, ValueInfo, ValueKey, ValueStatus, ValueTable};

use crate::errors::RtspMessageError;

pub mod method_names {
    pub const DESCRIBE: &str = "DESCRIBE";
    pub const GET_PARAMETER: &str = "GET_PARAMETER";
    pub const OPTIONS: &str = "OPTIONS";
    pub const PAUSE: &str = "PAUSE";
    pub const PLAY: &str = "PLAY";
    pub const PLAY_NOTIFY: &str = "PLAY_NOTIFY";
    pub const REDIRECT: &str = "REDIRECT";
    pub const SETUP: &str = "SETUP";
    pub const SET_PARAMETER: &str = "SET_PARAMETER";
    pub const TEARDOWN: &str = "TEARDOWN";
    pub const RECORD: &str = "RECORD";
    // v1.0
    pub const ANNOUNCE: &str = "ANNOUNCE";
}

pub const RTSP_METHODS: [&str; 12] = [
    method_names::DESCRIBE,
    method_names::GET_PARAMETER,
    method_names::OPTIONS,
    method_names::PAUSE,
    method_names::PLAY,
    method_names::PLAY_NOTIFY,
    method_names::REDIRECT,
    method_names::SETUP,
    method_names::SET_PARAMETER,
    method_names::TEARDOWN,
    method_names::ANNOUNCE,
    method_names::RECORD,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtspMethod {
    Describe,
    GetParameter,
    Options,
    Pause,
    Play,
    PlayNotify,
    Redirect,
    Setup,
    SetParameter,
    TearDown,
    Announce,
    Record,
}

// Method assignments are selected from the version at the end of the line.
impl wire_codec::InspectLabel for RtspMethod {}

const fn method(name: &'static str, summary: &'static str) -> ValueInfo {
    ValueInfo {
        key: ValueKey::Text(name),
        label: name,
        summary: Some(summary),
        status: ValueStatus::Assigned,
        refs: &[],
    }
}

macro_rules! method_table {
    ($table:ident, $name:literal, $spec:ident, $clause:literal, $($extra:ident => $summary:literal,)+) => {
        pub(crate) struct $table;

        impl InspectValues for $table {
            const TABLE: &'static ValueTable = {
                use method_names::*;
                static TABLE: ValueTable = ValueTable::new(
                    $name,
                    &[media_standards::$spec.reference(RefRole::ValueTable, Some($clause))],
                    &ValueTable::sorted([
                        method(DESCRIBE, "Retrieve a media description."),
                        method(GET_PARAMETER, "Read presentation or stream parameters."),
                        method(OPTIONS, "Query supported options and methods."),
                        method(PAUSE, "Suspend stream delivery."),
                        method(PLAY, "Start or resume stream delivery."),
                        method(REDIRECT, "Request that the client use another server."),
                        method(SETUP, "Establish transport parameters for a stream."),
                        method(SET_PARAMETER, "Set presentation or stream parameters."),
                        method(TEARDOWN, "Stop delivery and release session resources."),
                        $(method($extra, $summary),)+
                    ]),
                );
                &TABLE
            };
        }
    };
}

method_table!(
    MethodV1, "rtsp.method.v1", RFC2326, "10",
    ANNOUNCE => "Publish a session description in RTSP 1.0.",
    RECORD => "Start recording in RTSP 1.0.",
);
method_table!(
    MethodV2, "rtsp.method.v2", RFC7826, "Table 7",
    PLAY_NOTIFY => "Notify the client of a playback event in RTSP 2.0.",
);

impl From<&RtspMethod> for &'static str {
    fn from(value: &RtspMethod) -> Self {
        match value {
            RtspMethod::Describe => method_names::DESCRIBE,
            RtspMethod::GetParameter => method_names::GET_PARAMETER,
            RtspMethod::Options => method_names::OPTIONS,
            RtspMethod::Pause => method_names::PAUSE,
            RtspMethod::Play => method_names::PLAY,
            RtspMethod::PlayNotify => method_names::PLAY_NOTIFY,
            RtspMethod::Redirect => method_names::REDIRECT,
            RtspMethod::Setup => method_names::SETUP,
            RtspMethod::SetParameter => method_names::SET_PARAMETER,
            RtspMethod::TearDown => method_names::TEARDOWN,
            RtspMethod::Announce => method_names::ANNOUNCE,
            RtspMethod::Record => method_names::RECORD,
        }
    }
}

impl FromStr for RtspMethod {
    type Err = RtspMessageError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            method_names::DESCRIBE => Ok(Self::Describe),
            method_names::GET_PARAMETER => Ok(Self::GetParameter),
            method_names::OPTIONS => Ok(Self::Options),
            method_names::PAUSE => Ok(Self::Pause),
            method_names::PLAY => Ok(Self::Play),
            method_names::PLAY_NOTIFY => Ok(Self::PlayNotify),
            method_names::REDIRECT => Ok(Self::Redirect),
            method_names::SETUP => Ok(Self::Setup),
            method_names::SET_PARAMETER => Ok(Self::SetParameter),
            method_names::TEARDOWN => Ok(Self::TearDown),
            method_names::ANNOUNCE => Ok(Self::Announce),
            method_names::RECORD => Ok(Self::Record),
            _ => Err(RtspMessageError::UnknownMethod),
        }
    }
}

impl fmt::Display for RtspMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let str: &str = self.into();
        f.write_str(str)
    }
}
