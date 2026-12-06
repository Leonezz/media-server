use serde::{Deserialize, Serialize};

pub fn normalize_otlp_traces_endpoint(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "http://127.0.0.1:4318/v1/traces".to_owned();
    }
    let b = trimmed.trim_end_matches('/');
    if b.ends_with("/v1/traces") {
        return b.to_owned();
    }
    let has_custom_path = b
        .find("://")
        .map(|idx| b[idx + 3..].contains('/'))
        .unwrap_or_else(|| b.contains('/'));
    if !has_custom_path {
        format!("{b}/v1/traces")
    } else {
        b.to_owned()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtlpConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub service_name: String,
}

impl Default for OtlpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "http://127.0.0.1:4318/v1/traces".to_owned(),
            service_name: "yam_server".to_owned(),
        }
    }
}

impl OtlpConfig {
    pub fn new(
        enabled: bool,
        endpoint: impl Into<String>,
        service_name: impl Into<String>,
    ) -> Self {
        let ep = endpoint.into();
        let svc = service_name.into();
        Self {
            enabled,
            endpoint: normalize_otlp_traces_endpoint(&ep),
            service_name: if svc.trim().is_empty() {
                "yam_server".to_owned()
            } else {
                svc
            },
        }
    }

    pub fn from_env() -> Self {
        let endpoint = std::env::var("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .map(|raw| normalize_otlp_traces_endpoint(&raw))
            .unwrap_or_else(|| "http://127.0.0.1:4318/v1/traces".to_owned());

        let service_name = std::env::var("OTEL_SERVICE_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "yam_server".to_owned());

        let enabled = std::env::var("OTEL_SDK_DISABLED")
            .map(|v| !v.eq_ignore_ascii_case("true") && v != "1")
            .unwrap_or(true);

        Self {
            enabled,
            endpoint,
            service_name,
        }
    }
}
