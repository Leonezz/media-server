//! Trusted local configuration only. Clients cannot select an outbound URL.
use std::time::Duration;

use serde::Deserialize;
use stream_relay::{
    Activation, CmafMethod, Direction, EndpointOptions, MAX_JOBS, MoqPublishMode, Protocol, Pull,
    Push, RelayPlan, RtspTransportPreference, Transfer, WhepSignalingMode,
};
use stream_types::StreamIdentifier;
use yams_diagnostics::{Diagnostic, reason};

use super::{AppResult, RawAppConfig};

const FIELD: &str = "relay.jobs";
const MAX_INPUT: usize = 256 * 1024;

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum RtspTransport {
    Tcp,
    Udp,
    UdpFallbackTcp,
}

impl From<RtspTransport> for RtspTransportPreference {
    fn from(transport: RtspTransport) -> Self {
        match transport {
            RtspTransport::Tcp => Self::TcpInterleaved,
            RtspTransport::Udp => Self::UdpUnicast,
            RtspTransport::UdpFallbackTcp => Self::UdpWithTcpFallback,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum WhepMode {
    ClientOffer,
    ServerOffer,
}

impl From<WhepMode> for WhepSignalingMode {
    fn from(mode: WhepMode) -> Self {
        match mode {
            WhepMode::ClientOffer => Self::ClientOffer,
            WhepMode::ServerOffer => Self::ServerOffer,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MoqMode {
    Publish,
    Announce,
}

impl From<MoqMode> for MoqPublishMode {
    fn from(mode: MoqMode) -> Self {
        match mode {
            MoqMode::Publish => Self::PublishTracks,
            MoqMode::Announce => Self::PublishNamespace,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobInput {
    id: String,
    #[serde(default)]
    activation: Activation,
    direction: Direction,
    app: String,
    stream: String,
    url: String,
    protocol: Option<Protocol>,
    rtsp_transport: Option<RtspTransport>,
    cmaf_method: Option<CmafMethod>,
    whep_mode: Option<WhepMode>,
    moq_cert_sha256_hashes: Option<Vec<String>>,
    moq_token: Option<String>,
    moq_publish_mode: Option<MoqMode>,
}

impl RawAppConfig {
    pub(super) fn relay_plan(&self) -> AppResult<RelayPlan> {
        const IDLE: &str = "relay.idle_timeout_ms";
        let plan = self.relay_routes()?;
        let idle = self.get(IDLE, RelayPlan::DEFAULT_IDLE_TIMEOUT_MS)?;
        plan.try_with_idle_timeout(Duration::from_millis(idle))
            .map_err(|error| {
                let cause = error.diagnostic_or("relay.idle_timeout");
                self.invalid_value(IDLE, "expected 1 to 3600000 milliseconds", error, cause)
            })
    }

    fn relay_routes(&self) -> AppResult<RelayPlan> {
        let Some(raw) = self.value(FIELD) else {
            return Ok(RelayPlan::default());
        };
        if raw.len() > MAX_INPUT {
            return Err(self.error(FIELD, "relay configuration exceeds 256 KiB"));
        }
        let inputs: Vec<JobInput> = serde_json::from_str(raw).map_err(|error| {
            let cause = reason!("relay.syntax", line = error.line(), column = error.column());
            self.invalid_value(FIELD, "expected an array of relay jobs", error, cause)
        })?;
        if inputs.len() > MAX_JOBS {
            return Err(self.error(FIELD, "relay job limit exceeded"));
        }
        let mut jobs = Vec::with_capacity(inputs.len());
        for (index, input) in inputs.into_iter().enumerate() {
            let local = StreamIdentifier::new(input.app, input.stream).map_err(|error| {
                self.invalid_value(
                    FIELD,
                    "invalid local relay stream",
                    error,
                    reason!("relay.local_stream", index),
                )
            })?;
            let options = EndpointOptions {
                protocol: input.protocol,
                rtsp_transport: input.rtsp_transport.map(Into::into),
                cmaf_method: input.cmaf_method,
                whep_mode: input.whep_mode.map(Into::into),
                moq_cert_sha256_hashes: input.moq_cert_sha256_hashes,
                moq_token: input.moq_token,
                moq_publish_mode: input.moq_publish_mode.map(Into::into),
            };
            let transfer = match input.direction {
                Direction::Pull => {
                    Pull::try_with_options(&input.url, local, options).map(Transfer::Pull)
                }
                Direction::Push => {
                    Push::try_with_options(local, &input.url, options).map(Transfer::Push)
                }
            }
            .map_err(|error| {
                let cause = error.diagnostic_or("relay.endpoint").field("index", index);
                self.invalid_value(FIELD, "invalid relay endpoint", error, cause)
            })?;
            jobs.push((input.id, transfer, input.activation));
        }
        RelayPlan::try_with_activation(jobs).map_err(|error| {
            let cause = error.diagnostic_or("relay.plan");
            self.invalid_value(FIELD, "invalid relay plan", error, cause)
        })
    }
}
