pub mod config;
pub mod dash_stream;
pub mod errors;
pub mod handle;
pub mod manager;
pub mod obs;
mod registry;
mod transport;
pub mod window;
mod worker;

/// Encapsulation is part of the same authorization and lifecycle key as
/// the selected track set and layer. A TS window can never satisfy DASH.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SegmentFormat {
    Cmaf,
    DashIsoff,
    MpegTs,
}

impl SegmentFormat {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Cmaf => "cmaf",
            Self::DashIsoff => "dash-isoff",
            Self::MpegTs => "mpegts",
        }
    }
}

pub use config::{
    CmafPackagerConfig, CmafPackagerConfigBuilder, CmafPackagerConfigError, MAX_CMAF_BLOCK_TIMEOUT,
    MAX_CMAF_INIT_TIMEOUT,
};
pub use dash_stream::{DashChunkedSegmentStream, DashSegmentStream};
pub use errors::{CmafPackagerError, CmafPackagerResult};
pub use handle::CmafPackagerHandle;
pub use manager::CmafPackagerManager;
pub(crate) use registry::ResolvedWindow;
pub use window::{CmafCursor, CmafWindow, DashWindowSnapshot};

/// ISO/IEC 23009-1 §5.8.4.1. Live and on-demand MPDs must identify each
/// serialized PSSH by its own SystemID, including non-Common systems.
pub(crate) fn dash_content_protections(
    meta: &mp4_adapter::cenc::CencInitMetadata,
) -> Vec<dash_formats::types::ContentProtection> {
    use base64::Engine as _;
    use dash_formats::types::ContentProtection;
    use mp4_adapter::cenc::format_kid_uuid;

    let mut descriptors = Vec::with_capacity(1 + meta.pssh_boxes.len());
    descriptors.push(ContentProtection {
        scheme_id_uri: "urn:mpeg:dash:mp4protection:2011".to_owned(),
        value: Some(meta.scheme.dash_value_str().to_owned()),
        default_kid: Some(format_kid_uuid(&meta.kid)),
        pssh: None,
    });
    descriptors.extend(meta.pssh_boxes.iter().map(|pssh| ContentProtection {
        scheme_id_uri: uuid::Uuid::from_bytes(pssh.system_id()).urn().to_string(),
        value: None,
        default_kid: None,
        pssh: Some(base64::engine::general_purpose::STANDARD.encode(pssh.bytes())),
    }));
    descriptors
}

/// Use the actual tracks committed to the immutable init segment. The
/// request's track selector can be automatic even for audio-only sources.
fn init_mime(init: &mp4_adapter::cmaf::CmafInitSegment) -> &'static str {
    use iana_formats::media_types::{AUDIO_MP4, MediaTypeStatic, VIDEO_MP4};
    if init.has_video {
        VIDEO_MP4::MIME_TYPE
    } else {
        AUDIO_MP4::MIME_TYPE
    }
}
