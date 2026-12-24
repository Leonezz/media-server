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

pub use endpoint::{Pull, Push};
pub use error::RelayError;
pub use plan::{MAX_JOBS, PlanError, RelayPlan, Transfer};
pub use service::{JobPhase, JobStatus, JobWatcher, RelayService, ServiceError};
pub use session::{SessionEnd, SessionReport};
