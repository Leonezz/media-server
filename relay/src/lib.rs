//! One protocol client and one owned stream-center resource per transfer.
//!
//! Each transfer owns its media bridge and confirms local resource release.
//! Protocol clients own their bounded transport cleanup.

mod endpoint;
mod error;
mod plan;
mod pull;
mod push;
mod retry;
mod service;
mod session;

pub use endpoint::{CmafMethod, EndpointOptions, Pull, Push};
pub use error::RelayError;
pub use media_events::relay::{Direction, JobPhase, Protocol};
pub use moq_client::engine::MoqPublishMode;
pub use plan::{Activation, MAX_JOBS, PlanError, RelayListener, RelayPlan, Transfer};
pub use rtsp_client::engine::RtspTransportPreference;
pub use service::{
    ControlError, DemandCoordinator, DemandError, DemandLease, JobMonitor, JobStatus, JobWaitError,
    RelayHandle, RelayReader, RelayService, ServiceError,
};
pub use session::{SessionEnd, SessionReport};
pub use webrtc_client::client::WhepSignalingMode;
