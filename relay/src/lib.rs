//! One protocol client and one owned stream-center resource per transfer.
//!
//! Each operation is scoped to its caller. No per-frame fan-out task or
//! background connection can outlive the operation.

mod endpoint;
mod error;
mod plan;
mod pull;
mod push;
mod retry;
mod service;
mod session;

pub use endpoint::{CmafMethod, EndpointOptions, Protocol, Pull, Push};
pub use error::RelayError;
pub use moq_client::engine::MoqPublishMode;
pub use plan::{MAX_JOBS, PlanError, RelayListener, RelayPlan, Transfer};
pub use rtsp_client::engine::RtspTransportPreference;
pub use service::{JobMonitor, JobPhase, JobStatus, RelayService, ServiceError};
pub use session::{SessionEnd, SessionReport};
pub use webrtc_client::client::WhepSignalingMode;
