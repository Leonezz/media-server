//! Keep platform errors typed. Only stable operation names and small
//! numeric fields cross the diagnostics boundary.
use analyzer_core::FrameId;
use gstreamer as gst;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("GStreamer initialization failed")]
    Init(#[source] gst::glib::Error),
    #[error("no hardware display path for this profile on this platform")]
    UnsupportedProfile,
    #[error("hardware decoder factory is unavailable")]
    Factory(#[source] gst::glib::BoolError),
    #[error("the hardware decoder cannot accept the coded input caps")]
    InputCaps,
    #[error("cannot assemble hardware pipeline")]
    Link(#[source] gst::glib::BoolError),
    #[error("cannot start hardware pipeline")]
    Start(#[source] gst::StateChangeError),
    #[error("cannot stop hardware pipeline")]
    Stop(#[source] gst::StateChangeError),
    #[error("the hardware decoder reported an error")]
    Decode(#[source] gst::glib::Error),
    #[error("cannot feed a complete access unit")]
    Push(#[source] gst::FlowError),
    #[error("hardware display failed while processing a sample")]
    Sample(#[source] ContextError),
    #[error("cannot read output plane metadata or map the frame")]
    Mapping(#[source] gst::glib::BoolError),
    #[error("cannot verify luma after remapping a VA surface")]
    UnverifiedLuma,
    #[error("output geometry, sampling or color changed")]
    Layout,
    #[error("unidentified, missing or duplicated display")]
    Identity,
    #[error("missing pipeline bus or sample storage")]
    Missing,
    #[error("hardware display exceeded its deadline")]
    Timeout,
    #[error("display cancelled")]
    Cancelled,
}

impl Failure {
    #[track_caller]
    pub(super) fn on_sample(self, record: FrameId, operation: &'static str) -> Self {
        if matches!(self, Self::Cancelled) {
            return self;
        }
        let context = frame!(operation, failed_record = record.0).with_reason(self.diagnostic());
        Self::Sample(ContextError::with_frame(self, context))
    }
}

impl Diagnostic for Failure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Init(_) => reason!("video.gstreamer.init"),
            Self::UnsupportedProfile => reason!("video.gstreamer.unsupported_profile"),
            Self::Factory(_) => reason!("video.gstreamer.factory"),
            Self::InputCaps => reason!("video.gstreamer.input_caps"),
            Self::Link(_) => reason!("video.gstreamer.link"),
            Self::Start(_) => reason!("video.gstreamer.start"),
            Self::Stop(_) => reason!("video.gstreamer.stop"),
            Self::Decode(error) => {
                // Do not log the plugin's message, path, object name or debug text.
                let domain = if error.kind::<gst::StreamError>().is_some() {
                    "stream"
                } else if error.kind::<gst::ResourceError>().is_some() {
                    "resource"
                } else if error.kind::<gst::CoreError>().is_some() {
                    "core"
                } else {
                    "other"
                };
                reason!("video.gstreamer.decode", domain, status = error.code())
            }
            Self::Sample(source) => return source.diagnostic(),
            Self::Push(_) => reason!("video.gstreamer.push"),
            Self::Mapping(_) => reason!("video.gstreamer.mapping"),
            Self::UnverifiedLuma => reason!("video.gstreamer.unverified_luma"),
            Self::Layout => reason!("video.gstreamer.layout"),
            Self::Identity => reason!("video.gstreamer.identity"),
            Self::Missing => reason!("video.gstreamer.missing"),
            Self::Timeout => reason!("video.gstreamer.timeout"),
            Self::Cancelled => reason!("video.gstreamer.cancelled"),
        })
    }
}
