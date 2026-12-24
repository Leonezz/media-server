//! Keep platform errors typed. Only stable operation names and small
//! numeric fields cross the diagnostics boundary.
use gstreamer as gst;
use yams_diagnostics::{Diagnostic, Reason, reason};

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error("GStreamer initialization failed")]
    Init(#[source] gst::glib::Error),
    #[error("hardware decoder factory is unavailable")]
    Factory(#[source] gst::glib::BoolError),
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
    #[error("cannot read output plane metadata or map the frame")]
    Mapping(#[source] gst::glib::BoolError),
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

impl Diagnostic for Failure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Init(_) => reason!("video.gstreamer.init"),
            Self::Factory(_) => reason!("video.gstreamer.factory"),
            Self::Link(_) => reason!("video.gstreamer.link"),
            Self::Start(_) => reason!("video.gstreamer.start"),
            Self::Stop(_) => reason!("video.gstreamer.stop"),
            Self::Decode(_) => reason!("video.gstreamer.decode"),
            Self::Push(_) => reason!("video.gstreamer.push"),
            Self::Mapping(_) => reason!("video.gstreamer.mapping"),
            Self::Layout => reason!("video.gstreamer.layout"),
            Self::Identity => reason!("video.gstreamer.identity"),
            Self::Missing => reason!("video.gstreamer.missing"),
            Self::Timeout => reason!("video.gstreamer.timeout"),
            Self::Cancelled => reason!("video.gstreamer.cancelled"),
        })
    }
}
