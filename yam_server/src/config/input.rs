//! Source selection only. Parse domain values after choosing the winning source.
use std::{collections::BTreeMap, ffi::OsString, path::Path, str::FromStr};

use config::{File, FileFormat, Source};
use yams_diagnostics::{ContextError, Diagnostic, Reason, ResultExt, frame, reason};

use crate::{
    cli::AppCli,
    errors::{AppError, AppResult},
};

pub(super) struct RawAppConfig {
    fields: BTreeMap<&'static str, Input>,
    pub(super) otlp_base: bool,
}

struct Input {
    origin: &'static str,
    value: String,
}

fn invalid(field: &str, origin: &'static str, reason: &'static str) -> AppError {
    // Unknown keys and section names can themselves be user-controlled.
    let field = if field.len() <= 96
        && field
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        field
    } else {
        "config"
    };
    AppError::InvalidConfig {
        field: field.into(),
        origin,
        reason,
        source: None,
    }
}

#[track_caller]
pub(super) fn invalid_source(
    field: &'static str,
    origin: &'static str,
    reason: &'static str,
    error: impl std::error::Error + Send + Sync + 'static,
    cause: Reason,
) -> AppError {
    AppError::InvalidConfig {
        field: field.into(),
        origin,
        reason,
        source: Some(ContextError::with_frame(
            error,
            frame!("server.config", field, origin).with_reason(cause),
        )),
    }
}

type Sections = BTreeMap<String, config::Map<String, config::Value>>;

// INI interprets backslashes before the nested JSON parser sees them. Protect
// only a literal jobs array. Other scalars retain the normal INI escape rules.
fn preserve_ini_jobs(contents: String) -> String {
    if !contents.contains('\\') {
        return contents;
    }
    let mut protected = String::with_capacity(contents.len());
    for line in contents.split_inclusive('\n') {
        if let Some((key, value)) = line.split_once(['=', ':'])
            && key.trim() == "jobs"
            && (value.trim_start().starts_with('[') || value.trim_start().starts_with("'["))
        {
            protected.push_str(&line.replace('\\', "\\\\"));
        } else {
            protected.push_str(line);
        }
    }
    protected
}

fn read_file(path: &Path, origin: &'static str) -> AppResult<Sections> {
    let contents = std::fs::read_to_string(path).ctx(AppError::ReadConfig, |error| {
        frame!("server.read_config", origin).with_reason(error.diagnostic())
    })?;
    let format = match path.extension().and_then(|v| v.to_str()) {
        Some("ini") => FileFormat::Ini,
        Some("toml") => FileFormat::Toml,
        _ => return Err(invalid("config", origin, "expected an INI or TOML file")),
    };
    let contents = if format == FileFormat::Ini {
        preserve_ini_jobs(contents)
    } else {
        contents
    };
    // Parser errors can include whole lines containing TURN credentials.
    let sections = File::from_str(&contents, format)
        .collect()
        .map_err(|error| {
            let format = if format == FileFormat::Ini {
                "ini"
            } else {
                "toml"
            };
            invalid_source(
                "config",
                "file",
                "invalid file syntax",
                error,
                reason!("config.syntax", format, selected_by = origin),
            )
        })?;
    sections
        .into_iter()
        .map(|(section, value)| {
            let table = value.into_table().map_err(|error| {
                invalid_source(
                    "config",
                    "file",
                    "expected a configuration section",
                    error,
                    reason!("config.section"),
                )
            })?;
            Ok((section, table))
        })
        .collect()
}

fn environment_key(section: &str, name: &str) -> String {
    match (section, name) {
        ("logger", _) => format!("YAM_LOG_{name}"),
        ("observability", "service_name") => "OTEL_SERVICE_NAME".to_owned(),
        ("observability", _) => format!("YAM_{name}"),
        _ => format!(
            "YAM_{}_{}",
            section.trim_end_matches("_server"),
            name.replace('.', "_")
        ),
    }
    .to_ascii_uppercase()
}

// Only project the reviewed category. The parsed value and the parser's
// message can both contain credentials.
fn scalar_reason(error: &(dyn std::error::Error + 'static)) -> Reason {
    if let Some(error) = error.downcast_ref::<webrtc_server::config::WebRtcConfigError>() {
        error.diagnostic_or("webrtc.config")
    } else if error.is::<ice_formats::InvalidIceMode>() {
        reason!("ice.mode")
    } else if error.is::<std::net::AddrParseError>() {
        reason!("config.address")
    } else if error.is::<std::num::ParseIntError>() {
        reason!("config.integer")
    } else if error.is::<std::str::ParseBoolError>() {
        reason!("config.boolean")
    } else if error.is::<tracing::metadata::ParseLevelError>() {
        reason!("logger.level")
    } else {
        reason!("config.invalid_value")
    }
}

impl RawAppConfig {
    pub(super) fn load(cli: AppCli, env: impl Fn(&str) -> Option<OsString>) -> AppResult<Self> {
        let mut file = if let Some(path) = cli.config {
            read_file(&path, "CLI")?
        } else if let Some(path) = env("YAM_CONFIG") {
            read_file(Path::new(&path), "environment")?
        } else {
            BTreeMap::new()
        };
        let mut otlp_base = cli.otlp_endpoint.is_none() && cli.otlp_base_endpoint.is_some();

        // Skip overridden variables and only decode the selected input.
        let mut environment =
            |key: &'static str, section: &str, name: &str| -> AppResult<Option<String>> {
                let read = |variable: &str| -> AppResult<Option<String>> {
                    let Some(raw) = env(variable) else {
                        return Ok(None);
                    };
                    let value = raw.into_string().map_err(|value| {
                        invalid_source(
                            key,
                            "environment",
                            "expected Unicode text",
                            std::env::VarError::NotUnicode(value),
                            reason!("config.environment_encoding"),
                        )
                    })?;
                    Ok((!variable.starts_with("OTEL_") || !value.trim().is_empty())
                        .then_some(value))
                };
                match key {
                    "observability.otlp_endpoint" => {
                        if let Some(traces) = read("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")? {
                            return Ok(Some(traces));
                        }
                        let base = read("OTEL_EXPORTER_OTLP_ENDPOINT")?;
                        otlp_base = base.is_some();
                        Ok(base)
                    }
                    "observability.otlp_enable" => {
                        let explicit = read("YAM_OTLP_ENABLE")?;
                        if explicit.is_some() || cli.otlp_sdk_disabled.is_some() {
                            return Ok(explicit);
                        }
                        Ok(read("OTEL_SDK_DISABLED")?.and_then(|raw| {
                            match raw.trim().to_ascii_lowercase().as_str() {
                                "true" | "1" => Some("false".to_owned()),
                                "false" | "0" => None,
                                _ => Some(raw),
                            }
                        }))
                    }
                    _ => read(&environment_key(section, name)),
                }
            };

        let mut fields = BTreeMap::new();
        let mut field = |key: &'static str, arg: Option<String>| -> AppResult<()> {
            let (section, name) = key.split_once('.').expect("static section.field key");
            let from_file = file.get_mut(section).and_then(|table| {
                if let Some(val) = table.remove(name) {
                    return Some(val);
                }
                let (sub, leaf) = name.split_once('.')?;
                let entry = table.get_mut(sub)?;
                let (val, remove_sub) = match &mut entry.kind {
                    config::ValueKind::Table(subtable) => {
                        (subtable.remove(leaf), subtable.is_empty())
                    }
                    _ => return None,
                };
                if remove_sub {
                    table.remove(sub);
                }
                val
            });
            if file.get(section).is_some_and(|table| table.is_empty()) {
                file.remove(section);
            }
            let input = if let Some(value) = arg {
                Input {
                    origin: "CLI",
                    value,
                }
            } else if let Some(value) = environment(key, section, name)? {
                Input {
                    origin: "environment",
                    value,
                }
            } else if let Some(value) = from_file {
                // TOML may express the same job array as [[relay.jobs]].
                // Normalize only the winning source, preserving strict JSON validation.
                let value = if key == "relay.jobs"
                    && let config::ValueKind::Array(items) = &value.kind
                {
                    if items.len() > stream_relay::MAX_JOBS {
                        return Err(invalid(key, "file", "relay job limit exceeded"));
                    }
                    value
                        .try_deserialize::<serde_json::Value>()
                        .map(|jobs| jobs.to_string())
                } else {
                    value.into_string()
                };
                Input {
                    origin: "file",
                    value: value.map_err(|error| {
                        invalid_source(
                            key,
                            "file",
                            "expected a scalar",
                            error,
                            reason!("config.scalar"),
                        )
                    })?,
                }
            } else {
                return Ok(());
            };
            fields.insert(key, input);
            Ok(())
        };
        field("access.mode", None)?;
        field("access.local_browser_origins", cli.local_browser_origins)?;
        field("access.streams", None)?;
        field("relay.jobs", None)?;
        field("relay.idle_timeout_ms", None)?;
        field("access.local_relay_control", None)?;
        field("logger.level", cli.log_level)?;
        for (key, path) in [
            ("logger.dir", cli.log_dir),
            ("moq_server.cert_path", cli.moq_cert_path),
            ("moq_server.key_path", cli.moq_key_path),
            ("rtmps_server.cert_path", cli.rtmps_cert_path),
            ("rtmps_server.key_path", cli.rtmps_key_path),
            ("rtsps_server.cert_path", cli.rtsps_cert_path),
            ("rtsps_server.key_path", cli.rtsps_key_path),
            ("https_server.cert_path", cli.https_cert_path),
            ("https_server.key_path", cli.https_key_path),
            ("webrtc_server.ice_ca_cert", cli.webrtc_ice_ca_cert),
        ] {
            let value = path
                .map(|path| {
                    std::str::from_utf8(path.as_os_str().as_encoded_bytes())
                        .map(str::to_owned)
                        .map_err(|error| {
                            invalid_source(
                                key,
                                "CLI",
                                "expected a UTF-8 path",
                                error,
                                reason!("config.path_encoding", offset = error.valid_up_to()),
                            )
                        })
                })
                .transpose()?;
            field(key, value)?;
        }
        field("rtmp_server.enable", None)?;
        field("rtmp_server.address", None)?;
        field("rtmp_server.port", cli.rtmp_port.map(|v| v.to_string()))?;
        field("rtmp_server.chunk_size", None)?;
        field("rtmp_server.write_timeout_ms", None)?;
        field("rtmp_server.read_timeout_ms", None)?;
        field(
            "rtmps_server.enable",
            cli.rtmps_enable.map(|v| v.to_string()),
        )?;
        field("rtmps_server.address", None)?;
        field("rtmps_server.port", cli.rtmps_port.map(|v| v.to_string()))?;
        field("rtsp_server.enable", None)?;
        field("rtsp_server.address", None)?;
        field("rtsp_server.port", cli.rtsp_port.map(|v| v.to_string()))?;
        field(
            "rtsps_server.enable",
            cli.rtsps_enable.map(|v| v.to_string()),
        )?;
        field("rtsps_server.address", None)?;
        field("rtsps_server.port", cli.rtsps_port.map(|v| v.to_string()))?;
        field("rtsp_server.multicast.enable", None)?;
        field("rtsp_server.multicast.base_group", None)?;
        field("rtsp_server.multicast.group_count", None)?;
        field("rtsp_server.multicast.base_port", None)?;
        field("rtsp_server.multicast.ttl", None)?;
        field("rtsp_server.multicast.interface", None)?;
        field("rtsp_server.multicast.loopback", None)?;
        field("gb28181_server.enable", None)?;
        field("gb28181_server.address", None)?;
        field("gb28181_server.announced_media_ip", None)?;
        field("gb28181_server.port", None)?;
        field("gb28181_server.server_id", None)?;
        field("gb28181_server.domain", None)?;
        field("gb28181_server.realm", None)?;
        field("gb28181_server.password", None)?;
        field("gb28181_server.auto_invite_channels", None)?;
        field("gb28181_server.media_transport", None)?;
        field("http_server.enable", None)?;
        field("http_server.address", None)?;
        field("http_server.port", cli.http_port.map(|v| v.to_string()))?;
        field(
            "https_server.enable",
            cli.https_enable.map(|v| v.to_string()),
        )?;
        field("https_server.address", None)?;
        field("https_server.port", cli.https_port.map(|v| v.to_string()))?;
        field(
            "https_server.http3_enable",
            cli.https_http3_enable.map(|v| v.to_string()),
        )?;
        field("http_server.fmp4_fragment_mode", cli.fmp4_fragment_mode)?;
        field("http_server.fmp4_max_fragment_duration_ms", None)?;
        field(
            "http_server.cmaf_window_segments",
            cli.cmaf_window_segments.map(|v| v.to_string()),
        )?;
        field(
            "http_server.cmaf_target_segment_duration_ms",
            cli.cmaf_target_segment_duration_ms.map(|v| v.to_string()),
        )?;
        field(
            "http_server.cmaf_part_target_duration_ms",
            cli.cmaf_part_target_duration_ms.map(|v| v.to_string()),
        )?;
        field("http_server.cmaf_idle_timeout_ms", None)?;
        field("http_server.cmaf_eos_grace_ms", None)?;
        field("http_server.cmaf_cenc_scheme", None)?;
        field("http_server.cmaf_cenc_kid", None)?;
        field("http_server.cmaf_cenc_key_hex", None)?;
        field("http_server.cmaf_cenc_constant_iv_hex", None)?;
        field("http_server.cmaf_cenc_key_uri", None)?;
        let vod_root_str = cli
            .vod_root_dir
            .map(|path| {
                std::str::from_utf8(path.as_os_str().as_encoded_bytes())
                    .map(str::to_owned)
                    .map_err(|error| {
                        invalid_source(
                            "http_server.vod_root_dir",
                            "CLI",
                            "expected a UTF-8 path",
                            error,
                            reason!("config.path_encoding", offset = error.valid_up_to()),
                        )
                    })
            })
            .transpose()?;
        field("http_server.vod_root_dir", vod_root_str)?;
        field("http_server.vod_max_recording_bytes", None)?;
        field("http_server.vod_max_total_bytes", None)?;
        field(
            "http_server.vod_record_live_cmaf",
            cli.vod_record_live_cmaf.map(|v| v.to_string()),
        )?;
        field("webrtc_server.enable", None)?;
        field(
            "webrtc_server.address",
            cli.webrtc_address.map(|v| v.to_string()),
        )?;
        field("webrtc_server.port", cli.webrtc_port.map(|v| v.to_string()))?;
        field("webrtc_server.candidate_ips", cli.webrtc_candidate_ips)?;
        field("webrtc_server.announced_ips", cli.webrtc_announced_ips)?;
        field("webrtc_server.ice_mode", cli.webrtc_ice_mode)?;
        field("webrtc_server.ice_tcp", cli.webrtc_ice_tcp)?;
        field("webrtc_server.allow_tcp_fallback", None)?;
        field("webrtc_server.require_dual_stack", None)?;
        field("webrtc_server.ice_servers", cli.webrtc_ice_servers)?;
        field(
            "webrtc_server.ice_insecure",
            cli.webrtc_ice_insecure.map(|v| v.to_string()),
        )?;
        field("webrtc_server.ice_timeout_ms", None)?;
        field("moq_server.enable", cli.moq_enable.map(|v| v.to_string()))?;
        field("moq_server.address", cli.moq_address.map(|v| v.to_string()))?;
        field("moq_server.port", cli.moq_port.map(|v| v.to_string()))?;
        field("moq_server.object_relay_port", None)?;
        field("moq_server.webtransport_path", None)?;
        field(
            "moq_server.max_concurrent_sessions",
            cli.moq_max_concurrent_sessions.map(|v| v.to_string()),
        )?;
        field(
            "moq_server.max_pending_video_groups",
            cli.moq_max_pending_video_groups.map(|v| v.to_string()),
        )?;
        field("moq_server.setup_timeout_ms", None)?;
        field("moq_server.idle_timeout_ms", None)?;
        field("srt_server.enable", None)?;
        field("srt_server.address", None)?;
        field("srt_server.port", None)?;
        field("srt_server.default_app", None)?;
        field("srt_server.default_stream", None)?;
        field("srt_server.passphrase", None)?;
        field("srt_server.require_encryption", None)?;
        field("srt_server.pbkeylen", None)?;
        field("srt_server.latency_ms", None)?;
        field("srt_server.max_sessions", None)?;
        field("srt_server.idle_timeout_ms", None)?;
        field("srt_server.tlpktdrop", None)?;
        field("rist_server.enable", None)?;
        field("rist_server.address", None)?;
        field("rist_server.port", None)?;
        field("rist_server.profile", None)?;
        field("rist_server.mode", None)?;
        field("rist_server.app", None)?;
        field("rist_server.stream", None)?;
        field("rist_server.virt_dst_port", None)?;
        field("rist_server.buffer_ms", None)?;
        field("rist_server.max_sessions", None)?;
        field("rist_server.idle_timeout_ms", None)?;
        field(
            "observability.otlp_enable",
            cli.otlp_enable
                .or_else(|| cli.otlp_sdk_disabled.filter(|v| *v).map(|_| false))
                .map(|v| v.to_string()),
        )?;
        field(
            "observability.otlp_endpoint",
            cli.otlp_endpoint.or(cli.otlp_base_endpoint),
        )?;
        field("observability.service_name", cli.otlp_service_name)?;
        field("observability.prometheus_url", cli.prometheus_url)?;
        field("observability.grafana_url", cli.grafana_url)?;
        field("observability.grafana_embed_url", cli.grafana_embed_url)?;
        field("observability.jaeger_url", cli.jaeger_url)?;
        if let Some((section, table)) = file.into_iter().next() {
            let key = table
                .iter()
                .min_by(|(a, _), (b, _)| a.cmp(b))
                .map(|(k, v)| match &v.kind {
                    config::ValueKind::Table(subtable) => subtable
                        .keys()
                        .min()
                        .map(|sk| format!("{section}.{k}.{sk}"))
                        .unwrap_or_else(|| format!("{section}.{k}")),
                    _ => format!("{section}.{k}"),
                })
                .unwrap_or(section);
            return Err(invalid(&key, "file", "unknown field or section"));
        }
        Ok(Self { fields, otlp_base })
    }

    pub(super) fn origin(&self, key: &str) -> &'static str {
        self.fields.get(key).map_or("default", |v| v.origin)
    }

    pub(super) fn error(&self, key: &str, reason: &'static str) -> AppError {
        invalid(key, self.origin(key), reason)
    }

    #[track_caller]
    pub(super) fn invalid_value(
        &self,
        field: &'static str,
        reason: &'static str,
        error: impl std::error::Error + Send + Sync + 'static,
        cause: Reason,
    ) -> AppError {
        invalid_source(field, self.origin(field), reason, error, cause)
    }

    pub(super) fn value(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(|v| v.value.trim())
    }

    #[track_caller]
    pub(super) fn get<T: FromStr>(&self, key: &'static str, default: T) -> AppResult<T>
    where
        T::Err: std::error::Error + Send + Sync + 'static,
    {
        Ok(self.optional(key)?.unwrap_or(default))
    }

    #[track_caller]
    pub(super) fn optional<T: FromStr>(&self, key: &'static str) -> AppResult<Option<T>>
    where
        T::Err: std::error::Error + Send + Sync + 'static,
    {
        let Some(raw) = self.value(key) else {
            return Ok(None);
        };
        match raw.parse::<T>() {
            Ok(value) => Ok(Some(value)),
            Err(error) => {
                let cause = scalar_reason(&error);
                Err(self.invalid_value(key, "invalid value or out of range", error, cause))
            }
        }
    }
}
