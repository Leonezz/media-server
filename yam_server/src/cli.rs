use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Clone, Default, Parser)]
#[command(version, about, long_about)]
pub struct AppCli {
    /// Path to the INI/TOML configuration file
    #[arg(short, long, env = "YAM_CONFIG", value_name = "CONFIG_FILE")]
    pub config: Option<PathBuf>,

    /// Override logger level (trace, debug, info, warn, error)
    #[arg(long, env = "YAM_LOG_LEVEL", value_name = "LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Override rolling log output directory
    #[arg(long, env = "YAM_LOG_DIR", value_name = "LOG_DIR")]
    pub log_dir: Option<PathBuf>,

    /// Override RTMP server listen port
    #[arg(long, env = "YAM_RTMP_PORT", value_name = "RTMP_PORT")]
    pub rtmp_port: Option<u16>,

    /// Override HTTP / Studio API / WHIP-WHEP / HTTP-FLV listen port
    #[arg(long, env = "YAM_HTTP_PORT", value_name = "HTTP_PORT")]
    pub http_port: Option<u16>,

    /// Override RTSP server listen port
    #[arg(long, env = "YAM_RTSP_PORT", value_name = "RTSP_PORT")]
    pub rtsp_port: Option<u16>,

    /// Override WebRTC ICE/DTLS/SRTP UDP listen port
    #[arg(long, env = "YAM_WEBRTC_PORT", value_name = "WEBRTC_PORT")]
    pub webrtc_port: Option<u16>,

    /// Override WebRTC advertised ICE candidate IPs (comma-separated or "auto")
    #[arg(long, env = "YAM_WEBRTC_CANDIDATE_IPS", value_name = "IPS")]
    pub webrtc_candidate_ips: Option<String>,

    /// Override WebRTC NAT 1:1 public announced IPs (comma-separated)
    #[arg(long, env = "YAM_WEBRTC_ANNOUNCED_IPS", value_name = "IPS")]
    pub webrtc_announced_ips: Option<String>,

    /// Override WebRTC ICE operating mode (`lite` or `full`)
    #[arg(long, env = "YAM_WEBRTC_ICE_MODE", value_name = "MODE")]
    pub webrtc_ice_mode: Option<String>,

    /// Enable or disable WebRTC RFC 6544 / RFC 4571 ICE-TCP listener (`true` / `false`)
    #[arg(long, env = "YAM_WEBRTC_ENABLE_TCP", value_name = "BOOL")]
    pub webrtc_enable_tcp: Option<bool>,

    /// Override WebRTC advertised STUN/TURN ICE server URLs (comma-separated)
    #[arg(long, env = "YAM_WEBRTC_ICE_SERVERS", value_name = "URLS")]
    pub webrtc_ice_servers: Option<String>,

    /// Enable or disable Media over QUIC (MOQT + WebTransport) server (`true` / `false`)
    #[arg(long, env = "YAM_MOQ_ENABLE", value_name = "BOOL")]
    pub moq_enable: Option<bool>,

    /// Override Media over QUIC UDP listen port (serves both WebTransport/H3 and Native QUIC)
    #[arg(long, env = "YAM_MOQ_PORT", value_name = "MOQ_PORT")]
    pub moq_port: Option<u16>,

    /// Optional PEM certificate chain path for Media over QUIC server
    #[arg(long, env = "YAM_MOQ_CERT_PATH", value_name = "CERT_FILE")]
    pub moq_cert_path: Option<PathBuf>,

    /// Optional PKCS#8 PEM private key path for Media over QUIC server
    #[arg(long, env = "YAM_MOQ_KEY_PATH", value_name = "KEY_FILE")]
    pub moq_key_path: Option<PathBuf>,

    /// Enable or disable OpenTelemetry OTLP trace export (`true` / `false`)
    #[arg(long, env = "YAM_OTLP_ENABLE", value_name = "BOOL")]
    pub otlp_enable: Option<bool>,

    /// OpenTelemetry standard SDK disable switch (`true` disables OTLP unless `--otlp-enable` is set)
    #[arg(long, env = "OTEL_SDK_DISABLED", value_name = "BOOL")]
    pub otlp_sdk_disabled: Option<bool>,

    /// OpenTelemetry OTLP/HTTP traces endpoint URL (e.g. `http://127.0.0.1:4318/v1/traces`)
    #[arg(
        long,
        env = "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        value_name = "OTLP_TRACES_URL"
    )]
    pub otlp_endpoint: Option<String>,

    /// OpenTelemetry OTLP base endpoint URL (`http://127.0.0.1:4318`, `/v1/traces` appended automatically)
    #[arg(
        long,
        env = "OTEL_EXPORTER_OTLP_ENDPOINT",
        value_name = "OTLP_BASE_URL"
    )]
    pub otlp_base_endpoint: Option<String>,

    /// OpenTelemetry `service.name` resource attribute
    #[arg(long, env = "OTEL_SERVICE_NAME", value_name = "SERVICE_NAME")]
    pub otlp_service_name: Option<String>,

    /// External Prometheus base URL surfaced to YAMS Studio
    #[arg(long, env = "YAM_PROMETHEUS_URL", value_name = "PROMETHEUS_URL")]
    pub prometheus_url: Option<String>,

    /// External Grafana base URL surfaced to YAMS Studio
    #[arg(long, env = "YAM_GRAFANA_URL", value_name = "GRAFANA_URL")]
    pub grafana_url: Option<String>,

    /// External Grafana kiosk/dashboard iframe URL surfaced to YAMS Studio
    #[arg(long, env = "YAM_GRAFANA_EMBED_URL", value_name = "GRAFANA_EMBED_URL")]
    pub grafana_embed_url: Option<String>,

    /// External Jaeger UI / Query base URL surfaced to YAMS Studio
    #[arg(long, env = "YAM_JAEGER_URL", value_name = "JAEGER_URL")]
    pub jaeger_url: Option<String>,
}
