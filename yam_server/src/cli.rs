use std::path::PathBuf;

use clap::Parser;

#[derive(Clone, Default, Parser)]
#[command(version, about, long_about)]
pub struct AppCli {
    /// Path to the INI/TOML configuration file
    #[arg(short, long, value_name = "CONFIG_FILE")]
    pub config: Option<PathBuf>,

    /// Override logger level (trace, debug, info, warn, error)
    #[arg(long, value_name = "LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Override rolling log output directory
    #[arg(long, value_name = "LOG_DIR")]
    pub log_dir: Option<PathBuf>,

    /// Override RTMP server listen port
    #[arg(long, value_name = "RTMP_PORT")]
    pub rtmp_port: Option<u16>,

    /// Enable or disable RTMPS server (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub rtmps_enable: Option<bool>,

    /// Override RTMPS server listen port
    #[arg(long, value_name = "RTMPS_PORT")]
    pub rtmps_port: Option<u16>,

    /// PEM certificate chain path for RTMPS server
    #[arg(long, value_name = "CERT_FILE")]
    pub rtmps_cert_path: Option<PathBuf>,

    /// PEM private key path for RTMPS server
    #[arg(long, value_name = "KEY_FILE")]
    pub rtmps_key_path: Option<PathBuf>,

    /// Override HTTP / Studio API / WHIP-WHEP / HTTP-FLV listen port
    #[arg(long, value_name = "HTTP_PORT")]
    pub http_port: Option<u16>,

    /// Enable or disable HTTPS (HTTP/1.1 + HTTP/2) server (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub https_enable: Option<bool>,

    /// Override HTTPS server listen port
    #[arg(long, value_name = "HTTPS_PORT")]
    pub https_port: Option<u16>,

    /// PEM certificate chain path for HTTPS / HTTP/3 server
    #[arg(long, value_name = "CERT_FILE")]
    pub https_cert_path: Option<PathBuf>,

    /// PEM private key path for HTTPS / HTTP/3 server
    #[arg(long, value_name = "KEY_FILE")]
    pub https_key_path: Option<PathBuf>,

    /// Enable or disable HTTP/3 (QUIC/UDP) alongside HTTPS (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub https_http3_enable: Option<bool>,

    /// Additional trusted web origins for local-development, separated by commas
    #[arg(long, value_name = "ORIGINS")]
    pub local_browser_origins: Option<String>,

    /// Override HTTP-fMP4 fragment mode (`low-latency` or `every-keyframe`)
    #[arg(long, value_name = "MODE")]
    pub fmp4_fragment_mode: Option<String>,

    /// Override CMAF packager sliding window length in segments (HLS/DASH)
    #[arg(long, value_name = "SEGMENTS")]
    pub cmaf_window_segments: Option<usize>,

    /// Override CMAF packager target segment duration in milliseconds
    #[arg(long, value_name = "MS")]
    pub cmaf_target_segment_duration_ms: Option<u64>,

    /// Override CMAF packager target partial segment duration in milliseconds
    #[arg(long, value_name = "MS")]
    pub cmaf_part_target_duration_ms: Option<u64>,

    /// Local directory for VOD archives (enables `/vod/v1/` serving)
    #[arg(long, value_name = "VOD_DIR")]
    pub vod_root_dir: Option<PathBuf>,

    /// Record completed live CMAF sessions into the local VOD archive directory (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub vod_record_live_cmaf: Option<bool>,

    /// Override RTSP server listen port
    #[arg(long, value_name = "RTSP_PORT")]
    pub rtsp_port: Option<u16>,

    /// Enable or disable RTSPS server (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub rtsps_enable: Option<bool>,

    /// Override RTSPS server listen port
    #[arg(long, value_name = "RTSPS_PORT")]
    pub rtsps_port: Option<u16>,

    /// PEM certificate chain path for RTSPS server
    #[arg(long, value_name = "CERT_FILE")]
    pub rtsps_cert_path: Option<PathBuf>,

    /// PEM private key path for RTSPS server
    #[arg(long, value_name = "KEY_FILE")]
    pub rtsps_key_path: Option<PathBuf>,

    /// Override WebRTC listen address.
    #[arg(long)]
    pub webrtc_address: Option<std::net::IpAddr>,

    /// Override WebRTC ICE/DTLS/SRTP UDP listen port
    #[arg(long, value_name = "WEBRTC_PORT")]
    pub webrtc_port: Option<u16>,

    /// Override WebRTC advertised ICE candidate IPs (comma-separated or "auto")
    #[arg(long, value_name = "IPS")]
    pub webrtc_candidate_ips: Option<String>,

    /// Override WebRTC NAT 1:1 public announced IPs (comma-separated)
    #[arg(long, value_name = "IPS")]
    pub webrtc_announced_ips: Option<String>,

    /// Override WebRTC ICE operating mode (`lite` or `full`)
    #[arg(long, value_name = "MODE")]
    pub webrtc_ice_mode: Option<String>,

    /// ICE-TCP listener policy (disabled, best-effort, required)
    #[arg(long, value_name = "POLICY")]
    pub webrtc_ice_tcp: Option<String>,

    /// Override server-side WebRTC STUN/TURN ICE server URLs (comma-separated)
    #[arg(long, value_name = "URLS")]
    pub webrtc_ice_servers: Option<String>,

    /// Custom CA PEM file for Full-ICE STUNS/TURNS verification
    #[arg(long, value_name = "PEM_FILE")]
    pub webrtc_ice_ca_cert: Option<PathBuf>,

    /// Skip TLS verification for Full-ICE STUNS/TURNS connections (local development only)
    #[arg(long, value_name = "BOOL")]
    pub webrtc_ice_insecure: Option<bool>,

    /// Enable or disable Media over QUIC (MOQT + WebTransport) server (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub moq_enable: Option<bool>,

    /// Override MoQ listen address.
    #[arg(long)]
    pub moq_address: Option<std::net::IpAddr>,

    /// Override Media over QUIC UDP listen port (serves both WebTransport/H3 and Native QUIC)
    #[arg(long, value_name = "MOQ_PORT")]
    pub moq_port: Option<u16>,

    /// Maximum number of concurrent MoQ sessions
    #[arg(long)]
    pub moq_max_concurrent_sessions: Option<usize>,

    /// Maximum queued video groups per MoQ subscription
    #[arg(long)]
    pub moq_max_pending_video_groups: Option<usize>,

    /// Optional PEM certificate chain path for Media over QUIC server
    #[arg(long, value_name = "CERT_FILE")]
    pub moq_cert_path: Option<PathBuf>,

    /// Optional PKCS#8 PEM private key path for Media over QUIC server
    #[arg(long, value_name = "KEY_FILE")]
    pub moq_key_path: Option<PathBuf>,

    /// Enable or disable OpenTelemetry OTLP trace export (`true` / `false`)
    #[arg(long, value_name = "BOOL")]
    pub otlp_enable: Option<bool>,

    /// OpenTelemetry standard SDK disable switch (`true` disables OTLP unless `--otlp-enable` is set)
    #[arg(long, value_name = "BOOL")]
    pub otlp_sdk_disabled: Option<bool>,

    /// OpenTelemetry OTLP/HTTP traces endpoint URL (e.g. `http://127.0.0.1:4318/v1/traces`)
    #[arg(long, value_name = "OTLP_TRACES_URL")]
    pub otlp_endpoint: Option<String>,

    /// OpenTelemetry OTLP base endpoint URL (`http://127.0.0.1:4318`, `/v1/traces` appended automatically)
    #[arg(long, value_name = "OTLP_BASE_URL")]
    pub otlp_base_endpoint: Option<String>,

    /// OpenTelemetry `service.name` resource attribute
    #[arg(long, value_name = "SERVICE_NAME")]
    pub otlp_service_name: Option<String>,

    /// External Prometheus base URL surfaced to YAMS Studio
    #[arg(long, value_name = "PROMETHEUS_URL")]
    pub prometheus_url: Option<String>,

    /// External Grafana base URL surfaced to YAMS Studio
    #[arg(long, value_name = "GRAFANA_URL")]
    pub grafana_url: Option<String>,

    /// External Grafana kiosk/dashboard iframe URL surfaced to YAMS Studio
    #[arg(long, value_name = "GRAFANA_EMBED_URL")]
    pub grafana_embed_url: Option<String>,

    /// External Jaeger UI / Query base URL surfaced to YAMS Studio
    #[arg(long, value_name = "JAEGER_URL")]
    pub jaeger_url: Option<String>,
}
