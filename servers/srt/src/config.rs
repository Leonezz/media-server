use std::{
    fmt,
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};

use mpegts_adapter::MpegTsMuxPlan;
use srt_formats::KmKeyLen;
use srt_proto::{DEFAULT_SRT_LATENCY_MS, Passphrase};

use crate::errors::{SrtServerError, SrtServerResult};

#[derive(Clone)]
pub struct SrtServerConfig {
    pub address: IpAddr,
    pub port: u16,
    pub default_app: String,
    pub default_stream: Option<String>,
    pub passphrase: Option<Passphrase>,
    pub require_encryption: bool,
    pub key_len: KmKeyLen,
    pub latency_ms: u16,
    pub max_sessions: usize,
    pub idle_timeout: Duration,
    pub tlpktdrop: bool,
    /// MPEG-TS output layout for playback. Publications use their incoming PMT.
    pub egress_mux: MpegTsMuxPlan,
}

impl fmt::Debug for SrtServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SrtServerConfig")
            .field("address", &self.address)
            .field("port", &self.port)
            .field("default_app", &self.default_app)
            .field("default_stream", &self.default_stream)
            .field("has_passphrase", &self.passphrase.is_some())
            .field("require_encryption", &self.require_encryption)
            .field("key_len", &self.key_len)
            .field("latency_ms", &self.latency_ms)
            .field("max_sessions", &self.max_sessions)
            .field("idle_timeout", &self.idle_timeout)
            .field("tlpktdrop", &self.tlpktdrop)
            .field("egress_mux", &self.egress_mux)
            .finish()
    }
}

impl Default for SrtServerConfig {
    fn default() -> Self {
        Self {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 9000,
            default_app: "live".to_owned(),
            default_stream: None,
            passphrase: None,
            require_encryption: false,
            key_len: KmKeyLen::Aes128,
            latency_ms: DEFAULT_SRT_LATENCY_MS,
            max_sessions: 256,
            idle_timeout: Duration::from_secs(5),
            tlpktdrop: true,
            egress_mux: MpegTsMuxPlan::default(),
        }
    }
}

impl SrtServerConfig {
    pub fn validate(&self) -> SrtServerResult<()> {
        if self.default_app.is_empty() {
            return Err(SrtServerError::InvalidConfig("default_app cannot be empty"));
        }
        if self.max_sessions == 0 {
            return Err(SrtServerError::InvalidConfig("max_sessions must be > 0"));
        }
        if self.idle_timeout.is_zero() {
            return Err(SrtServerError::InvalidConfig("idle_timeout must be > 0"));
        }
        if self.require_encryption && self.passphrase.is_none() {
            return Err(SrtServerError::InvalidConfig(
                "require_encryption requires a passphrase",
            ));
        }
        Ok(())
    }

    pub fn with_passphrase(mut self, passphrase: Passphrase) -> Self {
        self.passphrase = Some(passphrase);
        self.require_encryption = true;
        self
    }

    pub fn with_default_stream(
        mut self,
        app: impl Into<String>,
        stream: impl Into<String>,
    ) -> Self {
        self.default_app = app.into();
        self.default_stream = Some(stream.into());
        self
    }
}
