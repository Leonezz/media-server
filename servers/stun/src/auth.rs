//! Listener-scoped credential lookup and sampled failure reporting for STUN and TURN.

use std::{sync::Mutex, time::Duration};

use server_utils::auth::{
    SharedStunProvider, StunAction, StunAuthError, StunAuthRequest, StunDecision,
};
use yams_diagnostics::{Diagnostic, FailureCount, ResultExt, frame, log_failure, reason};

use crate::errors::{StunAuthFailure, StunRequestError};

#[derive(Default)]
struct Failures {
    credential: FailureCount,
    timeout: FailureCount,
    unavailable: FailureCount,
    rejection: FailureCount,
}

/// Shared by all requests on a listener, including short-lived UDP sessions.
pub struct StunAuthenticator {
    provider: SharedStunProvider,
    failures: Mutex<Failures>,
}

impl StunAuthenticator {
    pub fn new(provider: SharedStunProvider) -> Self {
        Self {
            provider,
            failures: Mutex::default(),
        }
    }

    /// The inner result is the provider's decision. A timeout has no decision.
    pub async fn lookup(
        &self,
        request: &StunAuthRequest,
    ) -> Result<Result<StunDecision, StunAuthError>, StunAuthFailure> {
        const TIMEOUT: Duration = Duration::from_secs(3);
        tokio::time::timeout(TIMEOUT, self.provider.lookup(request))
            .await
            .ctx(StunAuthFailure::LookupTimeout, |_| {
                frame!("stun.lookup", timeout_s = TIMEOUT.as_secs())
                    .with_reason(reason!("stun.lookup_timeout"))
            })
    }

    pub fn invalid_credential(
        &self,
        protocol: &'static str,
        action: StunAction,
        error: &StunRequestError,
    ) {
        if !matches!(error, StunRequestError::Credential(_))
            || !tracing::enabled!(tracing::Level::DEBUG)
        {
            return;
        }
        let count = self
            .failures
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .credential
            .record();
        if let Some(count) = count {
            log_failure!(
                DEBUG,
                "stun.credential",
                error,
                error.diagnostic_or("stun.credential"),
                "Discarding invalid STUN credential",
                protocol = protocol,
                action = tracing::field::debug(action),
                count = count
            );
        }
    }

    pub fn failed(&self, protocol: &'static str, action: StunAction, error: &StunAuthFailure) {
        let count = {
            let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            match error {
                StunAuthFailure::LookupTimeout(_) => failures.timeout.record(),
                StunAuthFailure::Unavailable(_) => failures.unavailable.record(),
                StunAuthFailure::Rejection(_) => failures.rejection.record(),
            }
        };
        if let Some(count) = count {
            log_failure!(
                WARN,
                "stun.auth",
                error,
                error.diagnostic_or("stun.auth"),
                "Dropping request after local authentication failure",
                protocol = protocol,
                action = tracing::field::debug(action),
                count = count
            );
        }
    }
}
