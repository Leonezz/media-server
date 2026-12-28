use clap::Parser;

use ice_formats::IceServerConfig;

use super::*;

#[test]
fn explicit_arguments_override_defaults() {
    let cli = AppCli::try_parse_from([
        "yam_server",
        "--log-level",
        "debug",
        "--http-port",
        "8080",
        "--webrtc-candidate-ips",
        "10.0.0.5",
        "--otlp-base-endpoint",
        "http://otel-collector:4318",
        "--otlp-service-name",
        "yams-edge-01",
        "--otlp-sdk-disabled",
        "true",
        "--prometheus-url",
        "http://prom.internal:9090",
        "--grafana-url",
        "http://grafana.internal:3000",
        "--jaeger-url",
        "http://jaeger.internal:16686",
    ])
    .unwrap();

    let cfg = AppConfig::load_with_env(cli, |_| None).unwrap();
    assert_eq!(cfg.logger.level, tracing::Level::DEBUG);
    assert_eq!(cfg.http_server.config.port(), 8080);
    assert_eq!(
        cfg.webrtc_server.config.candidate_ips,
        "10.0.0.5".parse().unwrap()
    );
    assert!(!cfg.otlp().enabled);
    assert_eq!(
        cfg.otlp().endpoint.public_url(),
        "http://otel-collector:4318/v1/traces"
    );
    assert_eq!(cfg.otlp().service_name, "yams-edge-01");
    assert_eq!(
        cfg.observability.prometheus_url,
        "http://prom.internal:9090"
    );
    assert_eq!(
        cfg.observability.grafana_url,
        "http://grafana.internal:3000"
    );
    assert_eq!(cfg.observability.jaeger_url, "http://jaeger.internal:16686");
}

fn load(args: &[&str], env: &[(&str, &str)]) -> AppResult<AppConfig> {
    let cli =
        AppCli::try_parse_from(std::iter::once("yam_server").chain(args.iter().copied())).unwrap();
    AppConfig::load_with_env(cli, |name| {
        env.iter()
            .find(|(key, _)| name == *key)
            .map(|(_, v)| (*v).into())
    })
}

fn rejected(result: AppResult<AppConfig>) -> AppError {
    match result {
        Err(error) => error,
        Ok(_) => panic!("invalid configuration was accepted"),
    }
}

#[test]
fn example_has_one_opt_in_gb28181_listener() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/config.example.ini");
    let ini = std::fs::read_to_string(example).unwrap();
    assert_eq!(ini.matches("[gb28181_server]").count(), 1);
    let args = ["--config", example];
    assert!(!load(&args, &[]).unwrap().gb28181_server.enable);
    let cfg = load(
        &args,
        &[
            ("YAM_GB28181_ENABLE", "true"),
            ("YAM_GB28181_PASSWORD", "example-test-only"),
        ],
    )
    .unwrap();
    assert!(cfg.gb28181_server.enable);
    let gb = cfg.gb28181_server.config;
    assert_eq!(gb.sip_port, 5060);
    assert_eq!(gb.server_id.to_string(), "34020000002000000001");
    assert_eq!(gb.domain, "3402000000");
    assert_eq!(gb.announced_media_ip, None);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.ini");
    std::fs::write(
        &path,
        ini.replacen("domain = 3402000000", "domain = 3101000000", 1),
    )
    .unwrap();
    let cfg = load(&["--config", path.to_str().unwrap()], &[]).unwrap();
    assert_eq!(cfg.gb28181_server.config.domain, "3101000000");
}

#[test]
fn gb28181_announced_media_ip_resolves_file_and_environment() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("gb28181.ini");
    std::fs::write(
        &config,
        "[gb28181_server]\nenable=true\naddress=0.0.0.0\nannounced_media_ip=192.0.2.7\n",
    )
    .unwrap();
    let args = ["--config", config.to_str().unwrap()];
    let cfg = load(&args, &[]).unwrap();
    let gb = &cfg.gb28181_server.config;
    assert!(gb.address.is_unspecified());
    assert_eq!(gb.announced_media_ip, Some("192.0.2.7".parse().unwrap()));
    let cfg = load(&args, &[("YAM_GB28181_ANNOUNCED_MEDIA_IP", "192.0.2.8")]).unwrap();
    assert_eq!(
        cfg.gb28181_server.config.announced_media_ip,
        Some("192.0.2.8".parse().unwrap())
    );
    let error = rejected(load(
        &args,
        &[("YAM_GB28181_ANNOUNCED_MEDIA_IP", "invalid")],
    ));
    assert!(
        matches!(error, AppError::InvalidConfig {field, origin: "environment", ..} if field == "gb28181_server.announced_media_ip")
    );
}

#[test]
fn chunk_size_errors_keep_the_rtmp_cause_and_configuration_source() {
    for value in [1, 0xff_ffff, 0x100_0000, 0x7fff_ffff] {
        let cfg = load(&[], &[("YAM_RTMP_CHUNK_SIZE", &value.to_string())]).unwrap();
        assert_eq!(cfg.rtmp_session.chunk_size.get(), value);
    }
    for value in ["0", "2147483648", "4294967295"] {
        let err = rejected(load(&[], &[("YAM_RTMP_CHUNK_SIZE", value)]));
        assert!(
            matches!(&err, AppError::InvalidConfig {field, origin: "environment", ..} if field == "rtmp_server.chunk_size")
        );
        assert_eq!(err.reason().code(), "rtmp.invalid_chunk_size");
    }
}

#[test]
fn no_file_uses_defaults_but_an_explicit_missing_path_fails() {
    let cfg = load(&[], &[]).unwrap();
    assert!(cfg.moq().is_none());
    assert!(cfg.webrtc().is_none());
    assert_eq!(cfg.rtmp_server.config.port(), 1935);
    assert_eq!(cfg.moq_server.config.max_pending_video_groups.get(), 2);
    assert_eq!(cfg.moq_server.config.object_relay_port, None);
    for (args, env, origin) in [
        (vec!["--config", "missing-yams-config.ini"], vec![], "CLI"),
        (
            vec![],
            vec![("YAM_CONFIG", "missing-yams-config.ini")],
            "environment",
        ),
    ] {
        let err = rejected(load(&args, &env));
        assert!(matches!(err, AppError::ReadConfig(_)));
        let source = yams_diagnostics::find_source::<std::io::Error>(&err).unwrap();
        assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
        let message = err.public_message();
        assert!(message.contains(origin) && message.contains("io.not_found"));
        assert!(!message.contains("missing-yams-config"));
    }
}

#[test]
fn example_keeps_optional_listeners_off_and_supports_explicit_opt_in() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/config.example.ini");
    let from_file = |vars: &[(&str, &str)]| load(&["--config", example], vars).unwrap();
    let local = from_file(&[]);
    assert!(local.srt().is_none() && local.rist().is_none());
    assert!(!local.https_server.enable && !local.https_server.config.http3_enable);
    assert!(!local.rtsps_server.enable && !local.rtmps_server.enable);
    assert!(local.vod_archive.is_none());
    assert!(local.cmaf_packager.cenc().is_none());

    let live = from_file(&[("YAM_SRT_ENABLE", "true"), ("YAM_RIST_ENABLE", "true")]);
    assert_eq!(live.srt().unwrap().port, 9000);
    let rist = live.rist().unwrap();
    assert_eq!(rist.port, 1968);
    assert_eq!(rist.app, "live");
    assert_eq!(rist.stream, "rist");
}

#[test]
fn moq_object_relay_port_is_optional_checked_and_preserves_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("server.ini");
    std::fs::write(
        &path,
        "[moq_server]\nenable=true\nport=4443\nobject_relay_port=4444\n",
    )
    .unwrap();
    let args = ["--config", path.to_str().unwrap()];
    let cfg = load(&args, &[]).unwrap();
    assert_eq!(cfg.moq().unwrap().port, 4443);
    assert_eq!(cfg.moq().unwrap().object_relay_port, Some(4444));
    let cfg = load(
        &args,
        &[("YAM_MOQ_PORT", "0"), ("YAM_MOQ_OBJECT_RELAY_PORT", "0")],
    )
    .unwrap();
    assert_eq!(cfg.moq().unwrap().port, 0);
    assert_eq!(cfg.moq().unwrap().object_relay_port, Some(0));
    for value in ["4443", "65536", "invalid", ""] {
        let err = rejected(load(&args, &[("YAM_MOQ_OBJECT_RELAY_PORT", value)]));
        assert!(
            matches!(err, AppError::InvalidConfig { field, origin: "environment", .. }
            if field == "moq_server.object_relay_port")
        );
    }
    let err = rejected(load(&args, &[("YAM_MOQ_PORT", "4444")]));
    assert!(
        matches!(err, AppError::InvalidConfig { field, origin: "file", .. }
        if field == "moq_server.object_relay_port")
    );
}

#[test]
fn explicit_zero_and_false_win_over_environment_and_file() {
    let example = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/config.example.ini");
    let cfg = load(
        &[
            "--config",
            example,
            "--http-port",
            "0",
            "--moq-enable",
            "false",
            "--webrtc-ice-tcp",
            "disabled",
            "--otlp-base-endpoint",
            "http://cli:4318",
        ],
        &[
            ("YAM_CONFIG", "missing.ini"),
            ("YAM_HTTP_PORT", "invalid"),
            ("YAM_MOQ_ENABLE", "true"),
            ("YAM_WEBRTC_ICE_TCP", "required"),
            ("YAM_RTMP_PORT", "21935"),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://env/traces"),
        ],
    )
    .unwrap();
    assert_eq!(cfg.http_server.config.port(), 0);
    assert_eq!(cfg.rtmp_server.config.port(), 21935);
    assert_eq!(cfg.webrtc().unwrap().port, 8080);
    assert_eq!(
        cfg.webrtc().unwrap().ice_tcp,
        webrtc_server::config::IceTcp::Disabled
    );
    assert!(cfg.moq().is_none());
    assert_eq!(
        cfg.otlp().endpoint.public_url(),
        "http://cli:4318/v1/traces"
    );
}

#[test]
fn same_source_traces_endpoint_precedes_base_endpoint() {
    let cfg = load(
        &[],
        &[
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://otel/path"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://otel:4318"),
            ("OTEL_SDK_DISABLED", "true"),
        ],
    )
    .unwrap();
    assert_eq!(cfg.otlp().endpoint.public_url(), "http://otel/path");
    assert!(!cfg.otlp().enabled);
    let cfg = load(
        &[
            "--otlp-enable",
            "true",
            "--otlp-sdk-disabled",
            "true",
            "--otlp-base-endpoint",
            "http://cli",
            "--otlp-endpoint",
            "http://cli/traces",
        ],
        &[],
    )
    .unwrap();
    assert_eq!(cfg.otlp().endpoint.public_url(), "http://cli/traces");
    assert!(cfg.otlp().enabled);
}

#[test]
fn empty_certificate_paths_use_ephemeral_but_never_mask_a_partial_pair() {
    let path = std::env::temp_dir().join(format!("yam-empty-paths-{}.ini", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    std::io::Write::write_all(
        &mut file,
        b"[moq_server]\nenable = true\ncert_path =  \nkey_path = \n",
    )
    .unwrap();
    let args = ["--config", path.to_str().unwrap()];
    let empty = load(&args, &[("OTEL_SDK_DISABLED", "  ")]);
    let partial = load(&args, &[("YAM_MOQ_CERT_PATH", "cert.pem")]);
    std::fs::remove_file(&path).unwrap();
    assert!(matches!(
        empty.unwrap().moq().unwrap().certificate,
        CertificateSource::Ephemeral
    ));
    assert!(
        rejected(partial)
            .to_string()
            .contains("moq_server.cert_path")
    );
}

#[test]
fn rejects_unsafe_limits_and_partial_certificate_pairs_in_all_modes() {
    for (flag, value, field) in [
        (
            "--moq-max-pending-video-groups",
            "0",
            "moq_server.max_pending_video_groups",
        ),
        (
            "--moq-max-concurrent-sessions",
            "0",
            "moq_server.max_concurrent_sessions",
        ),
        ("--moq-cert-path", "sensitive", "moq_server.cert_path"),
        ("--moq-key-path", "sensitive", "moq_server.key_path"),
    ] {
        let err = rejected(load(&[flag, value], &[]));
        assert!(err.to_string().contains(field));
        if flag.ends_with("-path") {
            assert!(
                yams_diagnostics::find_source::<moq_server::config::InvalidCertificatePair>(&err)
                    .is_some()
            );
            assert_eq!(err.reason().code(), "moq.certificate_pair");
        }
        assert!(!format!("{err:?} {}", err.public_message()).contains("sensitive"));
    }
    for name in [
        "YAM_MOQ_MAX_PENDING_VIDEO_GROUPS",
        "YAM_MOQ_MAX_CONCURRENT_SESSIONS",
    ] {
        assert!(load(&[], &[(name, "0")]).is_err());
    }
    let overflow = rejected(load(
        &[],
        &[("YAM_MOQ_IDLE_TIMEOUT_MS", "18446744073709551615")],
    ));
    assert_eq!(overflow.reason().code(), "moq.idle_timeout");
    assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&overflow).is_none());
    for name in ["YAM_MOQ_IDLE_TIMEOUT_MS", "YAM_MOQ_SETUP_TIMEOUT_MS"] {
        let malformed = rejected(load(&[], &[(name, "PRIVATE")]));
        assert_eq!(malformed.reason().code(), "config.integer");
        assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&malformed).is_some());
        assert!(!malformed.public_message().contains("PRIVATE"));
    }
    let cfg = load(
        &[
            "--moq-enable",
            "true",
            "--moq-max-pending-video-groups",
            "1",
            "--moq-cert-path",
            "cert.pem",
        ],
        &[("YAM_MOQ_KEY_PATH", "key.pem")],
    )
    .unwrap();
    assert_eq!(cfg.moq().unwrap().max_pending_video_groups.get(), 1);
    assert!(matches!(
        cfg.moq().unwrap().certificate,
        CertificateSource::Pem(_)
    ));
}

#[test]
fn invalid_candidates_never_fall_back_to_auto_and_errors_omit_credentials() {
    for value in [
        "127.0.0.1,bad",
        "unknown",
        "",
        "auto,::1",
        "0.0.0.0",
        "127.0.0.1,",
    ] {
        assert!(load(&["--webrtc-candidate-ips", value], &[]).is_err());
    }
    for (name, value) in [
        ("YAM_WEBRTC_ANNOUNCED_IPS", "127.0.0.1,secret"),
        ("YAM_WEBRTC_ICE_MODE", "secret"),
        (
            "YAM_WEBRTC_ICE_SERVERS",
            "stun:ok,turn:user:secret@host:bad",
        ),
        ("YAM_WEBRTC_ADDRESS", "secret"),
    ] {
        let err = rejected(load(&[], &[(name, value)]));
        assert!(format!("{err}").contains("environment"));
        assert!(!format!("{err} {err:?}").contains("secret"));
    }
    let server = IceServerConfig::turn("turn:localhost", "alice", "secret");
    assert!(!format!("{server:?}").contains("secret"));
}

#[test]
fn invalid_scalars_retain_the_winning_origin_source_and_field_call_site() {
    use yams_diagnostics::{DiagnosticReport, find_source};

    let error = rejected(load(
        &[],
        &[(
            "YAM_WEBRTC_ICE_SERVERS",
            "stun:host,turn:user:PRIVATE@host:bad",
        )],
    ));
    assert!(
        matches!(&error, AppError::InvalidConfig { field, origin: "environment", .. } if field == "webrtc_server.ice_servers")
    );
    assert!(find_source::<webrtc_server::config::WebRtcConfigError>(&error).is_some());
    assert!(find_source::<ice_formats::IceServerError>(&error).is_some());
    assert!(find_source::<std::num::ParseIntError>(&error).is_some());
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "ice.port");
    let ops: Vec<_> = report
        .frames()
        .iter()
        .map(|frame| frame.operation())
        .collect();
    assert_eq!(ops, ["server.config", "webrtc.ice_server"]);
    let text = error.public_message();
    for field in [
        "number=2",
        "webrtc_server.ice_servers",
        "origin=environment",
        "yam_server/src/config.rs:",
        "servers/webrtc/src/config.rs:",
    ] {
        assert!(text.contains(field), "{text}");
    }
    assert!(!format!("{error:?} {text}").contains("PRIVATE"));

    for (flag, value, code) in [
        ("--webrtc-ice-mode", "PRIVATE", "ice.mode"),
        ("--webrtc-ice-tcp", "PRIVATE", "webrtc.ice_tcp"),
        (
            "--webrtc-announced-ips",
            "127.0.0.1,PRIVATE",
            "webrtc.invalid_address",
        ),
        (
            "--webrtc-candidate-ips",
            "127.0.0.1,0.0.0.0",
            "webrtc.not_unicast",
        ),
        ("--log-level", "PRIVATE", "logger.level"),
    ] {
        let err = rejected(load(&[flag, value], &[]));
        assert_eq!(err.reason().code(), code);
        assert!(err.public_message().contains("origin=CLI"));
        assert!(!format!("{err} {err:?} {}", err.public_message()).contains("PRIVATE"));
    }
    let bad_port = rejected(load(&[], &[("YAM_HTTP_PORT", "70000")]));
    assert!(find_source::<std::num::ParseIntError>(&bad_port).is_some());
    assert_eq!(bad_port.reason().code(), "config.integer");
    let bad_address = rejected(load(&[], &[("YAM_HTTP_ADDRESS", "not an address")]));
    assert_eq!(bad_address.reason().code(), "config.address");
    let bad_bool = rejected(load(&[], &[("YAM_HTTP_ENABLE", "TRUE")]));
    assert_eq!(bad_bool.reason().code(), "config.boolean");
    assert!(load(&["--http-port", "0"], &[("YAM_HTTP_PORT", "PRIVATE")]).is_ok());
}

#[cfg(unix)]
#[test]
fn non_unicode_variables_fail_only_when_selected() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let invalid = || OsString::from_vec(b"PRIVATE\xff".to_vec());
    let error = rejected(AppConfig::load_with_env(Default::default(), |name| {
        (name == "YAM_HTTP_PORT").then(invalid)
    }));
    assert!(matches!(
        yams_diagnostics::find_source::<std::env::VarError>(&error),
        Some(std::env::VarError::NotUnicode(_))
    ));
    assert_eq!(error.reason().code(), "config.environment_encoding");
    assert!(!format!("{error:?} {}", error.public_message()).contains("PRIVATE"));
    let cli = AppCli {
        moq_key_path: Some(invalid().into()),
        ..Default::default()
    };
    let path = rejected(AppConfig::load_with_env(cli, |_| None));
    assert!(yams_diagnostics::find_source::<std::str::Utf8Error>(&path).is_some());
    let message = path.public_message();
    assert!(message.contains("moq_server.key_path") && message.contains("config.path_encoding"));
    assert!(!format!("{path:?} {message}").contains("PRIVATE"));
    let cli = AppCli::try_parse_from(["yam_server", "--http-port", "0"]).unwrap();
    let cfg = AppConfig::load_with_env(cli, |key| match key {
        "YAM_HTTP_PORT" | "OTEL_EXPORTER_OTLP_ENDPOINT" | "OTEL_SDK_DISABLED" => Some(invalid()),
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT" => Some("http://host/custom".into()),
        "YAM_OTLP_ENABLE" => Some("true".into()),
        _ => None,
    })
    .unwrap();
    assert_eq!(cfg.http_server.config.port(), 0);
    assert_eq!(cfg.otlp().endpoint.public_url(), "http://host/custom");
    assert!(cfg.otlp().enabled);
}

#[test]
fn toml_syntax_unknown_fields_and_overridden_values() {
    let path = std::env::temp_dir().join(format!("yam-config-{}.toml", std::process::id()));
    let mut file = std::fs::File::create_new(&path).unwrap();
    let mut read = |contents: &str| {
        use std::io::{Seek, Write};
        file.set_len(0).unwrap();
        file.rewind().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        load(
            &["--config", path.to_str().unwrap(), "--http-port", "0"],
            &[],
        )
    };
    let unknown = rejected(read("[http_server]\nworkers=4"));
    let syntax = rejected(read("[webrtc_server]\nice_servers=\"turn:secret"));
    let section = rejected(read("http_server=\"secret\""));
    let list = rejected(read("[webrtc_server]\nice_servers=[\"turn:secret\"]"));
    let bad_port = read("[http_server]\nport=\"ignored\"\n[rtsp_server]\nport=0");
    let bad_limit = read("[moq_server]\nmax_pending_video_groups=0");
    let empty_section = read("[typo]");
    std::fs::remove_file(&path).unwrap();
    assert!(unknown.to_string().contains("http_server.workers"));
    for (error, code) in [
        (syntax, "config.syntax"),
        (section, "config.section"),
        (list, "config.scalar"),
    ] {
        assert!(yams_diagnostics::find_source::<config::ConfigError>(&error).is_some());
        assert_eq!(error.reason().code(), code);
        let message = error.public_message();
        assert!(
            message.contains("origin=file") && message.contains("config/input.rs:"),
            "{message}"
        );
        assert!(!format!("{error} {error:?} {message}").contains("secret"));
    }
    assert_eq!(bad_port.unwrap().rtsp_server.config.port(), 0);
    assert!(bad_limit.is_err());
    assert!(empty_section.is_err());
}

#[test]
fn collector_urls_validate_transport_and_hide_export_query() {
    let https = load(&["--otlp-endpoint", "https://collector/traces"], &[]).unwrap();
    assert_eq!(
        https.otlp().endpoint.public_url(),
        "https://collector/traces"
    );
    for (url, code) in [
        ("ftp://secret", "otlp.endpoint_transport"),
        ("not-a-url-secret", "otlp.endpoint_parse"),
        ("https://host/#secret", "otlp.endpoint_fragment"),
        ("http://u:secret@host", "otlp.endpoint_credentials"),
        ("https://host:0/secret", "otlp.endpoint_port"),
    ] {
        let err = rejected(load(&["--otlp-endpoint", url], &[]));
        assert!(
            yams_diagnostics::find_source::<observability::otlp::InvalidEndpoint>(&err).is_some()
        );
        assert_eq!(err.reason().code(), code);
        let message = err.public_message();
        assert!(
            message.contains(code) && message.contains("CLI") && message.contains("config.rs:"),
            "{message}"
        );
        assert!(!format!("{err} {err:?} {message}").contains("secret"));
    }
    let error = rejected(load(
        &[],
        &[("OTEL_EXPORTER_OTLP_ENDPOINT", "http://host:secret")],
    ));
    assert!(error.public_message().contains("environment"));
    assert!(matches!(
        yams_diagnostics::find_source::<observability::otlp::InvalidEndpoint>(&error),
        Some(observability::otlp::InvalidEndpoint::Parse(_))
    ));
    let cfg = load(
        &[
            "--otlp-base-endpoint",
            "http://host:4318/tenant/?token=secret",
        ],
        &[("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "http://other/custom")],
    )
    .unwrap();
    assert_eq!(
        cfg.otlp().endpoint.public_url(),
        "http://host:4318/tenant/v1/traces"
    );
}

#[test]
fn studio_origins_are_exact_and_selected_before_validation() {
    let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../config/config.example.ini");
    let args = ["-c", file];
    let official = "https://yams.zhuwenq.cc";
    let auth = load(&args, &[]).unwrap().admission().unwrap();
    assert!(auth.browser_origins().allows(official));
    assert!(
        !auth
            .browser_origins()
            .allows("https://yams.zhuwenq.cc:1234")
    );
    let key = "YAM_ACCESS_LOCAL_BROWSER_ORIGINS";
    let auth = load(
        &args,
        &[(key, "https://self.example, http://localhost:1234")],
    )
    .unwrap()
    .admission()
    .unwrap();
    assert!(auth.browser_origins().allows("https://self.example"));
    assert!(auth.browser_origins().allows("http://localhost:1234"));
    assert!(!auth.browser_origins().allows(official));
    assert!(auth.browser_origins().allows("http://127.0.0.1:5173"));
    for value in [
        "*",
        "https://*.example",
        "null",
        "file://host",
        "https://name@host",
        "https://host/studio",
        "https://host?token=secret",
        "https://host#fragment",
        "http://localhost:0",
        "https://a,,https://b",
    ] {
        let error = rejected(load(&args, &[(key, value)]));
        assert_eq!(error.reason().code(), "access.browser_origin");
        assert!(yams_diagnostics::find_source::<server_utils::auth::AuthError>(&error).is_some());
        assert!(!error.public_message().contains("secret"));
        assert!(matches!(error, AppError::InvalidConfig {
            field, origin: "environment", ..
        } if field == "access.local_browser_origins"));
    }
}

#[test]
fn admission_validation_identifies_the_bad_entry_and_listener_without_values() {
    let error = rejected(load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "public-playback"),
            ("YAM_ACCESS_STREAMS", "live/ok,private/PRIVATE?token"),
        ],
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<stream_types::InvalidStreamValue>(&error),
        Some(stream_types::InvalidStreamValue::Target)
    ));
    let message = error.public_message();
    assert!(
        message.contains("access.stream") && message.contains("number=2"),
        "{message}"
    );
    assert!(!message.contains("PRIVATE"));

    let config = load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_HTTP_ADDRESS", "192.0.2.7"),
        ],
    )
    .unwrap();
    let error = config.validate().unwrap_err();
    assert_eq!(
        yams_diagnostics::find_source::<std::io::Error>(&error)
            .unwrap()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let message = error.public_message();
    assert!(
        message.contains("protocol=http") && message.contains("io.permission_denied"),
        "{message}"
    );
    assert!(!message.contains("192.0.2.7") && !message.contains("truncated"));
}

#[test]
fn development_defaults_cover_udp_and_ignore_empty_otel_overrides() {
    let cfg = load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_WEBRTC_ENABLE", "true"),
            ("YAM_MOQ_ENABLE", "true"),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", ""),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://collector:4318"),
        ],
    )
    .unwrap();
    cfg.validate().unwrap();
    assert!(cfg.webrtc().unwrap().address.is_loopback());
    assert!(cfg.moq().unwrap().address.is_loopback());
    assert_eq!(
        cfg.otlp().endpoint.public_url(),
        "http://collector:4318/v1/traces"
    );
    assert!(
        load(
            &["--moq-address", "0.0.0.0", "--moq-enable", "true"],
            &[("YAM_ACCESS_MODE", "local-development")]
        )
        .unwrap()
        .validate()
        .is_err()
    );
}

#[test]
fn http_fmp4_and_cmaf_packager_config_validate_and_apply_overrides() {
    use http_server::sessions::{
        cmaf_packager::CmafPackagerManager, httpfmp4::session::HttpFmp4SessionConfigError,
    };

    let cfg = load(
        &[
            "--fmp4-fragment-mode",
            "every-keyframe",
            "--cmaf-window-segments",
            "8",
            "--cmaf-target-segment-duration-ms",
            "8000",
            "--cmaf-part-target-duration-ms",
            "400",
        ],
        &[],
    )
    .unwrap();
    assert_eq!(
        cfg.httpfmp4_config.fragment_mode(),
        FragmentMode::EveryKeyframe
    );
    assert_eq!(cfg.cmaf_packager.window_segments(), 8);
    assert_eq!(
        cfg.cmaf_packager.segmenter().target_segment_duration_ns,
        8_000_000_000
    );
    assert_eq!(
        cfg.cmaf_packager.segmenter().part_target_duration_ns,
        400_000_000
    );
    assert_eq!(cfg.cmaf_packager.block_timeout(), Duration::from_secs(24));

    for bad in [
        ["--fmp4-fragment-mode", "invalid"].as_slice(),
        ["--fmp4-fragment-mode", "low_latency"].as_slice(),
        ["--fmp4-fragment-mode", "every_keyframe"].as_slice(),
        ["--cmaf-window-segments", "1"].as_slice(),
        ["--cmaf-window-segments", "129"].as_slice(),
        ["--cmaf-target-segment-duration-ms", "100"].as_slice(),
        ["--cmaf-target-segment-duration-ms", "60001"].as_slice(),
        [
            "--cmaf-target-segment-duration-ms",
            "2000",
            "--cmaf-part-target-duration-ms",
            "2000",
        ]
        .as_slice(),
        ["--cmaf-part-target-duration-ms", "2500"].as_slice(),
    ] {
        assert!(load(bad, &[]).is_err(), "expected error for {:?}", bad);
    }

    for env_bad in [
        ("YAM_HTTP_FMP4_MAX_FRAGMENT_DURATION_MS", "0"),
        ("YAM_HTTP_FMP4_MAX_FRAGMENT_DURATION_MS", "60001"),
        (
            "YAM_HTTP_FMP4_MAX_FRAGMENT_DURATION_MS",
            "18446744073709551615",
        ),
        ("YAM_HTTP_CMAF_IDLE_TIMEOUT_MS", "3999"),
        ("YAM_HTTP_CMAF_IDLE_TIMEOUT_MS", "86400001"),
        ("YAM_HTTP_CMAF_EOS_GRACE_MS", "3600001"),
    ] {
        assert!(
            load(&[], &[env_bad]).is_err(),
            "expected error for {:?}",
            env_bad
        );
    }

    // Regression (Comment #13): Verify the exact same invalid cases fail consistently with matching
    // reasons across CLI (`yam_server`), library `try_new` / `builder`, and embedded `AppConfig` /
    // `HttpServer` setup — with zero silent clamping!
    let cmaf_cases = [
        (
            vec!["--cmaf-window-segments", "1"],
            vec![],
            CmafPackagerConfig::builder().window_segments(1).build(),
            CmafPackagerConfigError::InvalidWindowSegments,
        ),
        (
            vec![
                "--cmaf-target-segment-duration-ms",
                "2000",
                "--cmaf-part-target-duration-ms",
                "2000",
            ],
            vec![],
            CmafPackagerConfig::builder()
                .segmenter(CmafSegmenterConfig {
                    target_segment_duration_ns: 2_000_000_000,
                    part_target_duration_ns: 2_000_000_000,
                    ..Default::default()
                })
                .build(),
            CmafPackagerConfigError::InvalidPartTargetDuration,
        ),
        (
            vec!["--cmaf-target-segment-duration-ms", "2000"],
            vec![("YAM_HTTP_CMAF_IDLE_TIMEOUT_MS", "3999")],
            CmafPackagerConfig::builder()
                .idle_timeout(Duration::from_millis(3999))
                .segmenter(CmafSegmenterConfig {
                    target_segment_duration_ns: 2_000_000_000,
                    ..Default::default()
                })
                .build(),
            CmafPackagerConfigError::InvalidIdleTimeout,
        ),
    ];

    for (args, env, lib_res, expected_err) in cmaf_cases {
        let error = rejected(load(&args, &env));
        assert_eq!(
            yams_diagnostics::find_source::<CmafPackagerConfigError>(&error),
            Some(&expected_err)
        );
        assert_eq!(error.reason().code(), "cmaf.config");
        let cli_err = error.to_string();
        let lib_err = lib_res.expect_err("library constructor must reject invalid CMAF config");
        assert_eq!(lib_err, expected_err);
        assert!(
            cli_err.contains(lib_err.reason()),
            "CLI error `{cli_err}` did not match library error `{}`",
            lib_err.reason()
        );
    }

    assert_eq!(
        CmafPackagerConfig::try_new(
            1,
            256,
            Duration::from_secs(30),
            Duration::from_secs(15),
            Duration::from_secs(5),
            Duration::from_secs(6),
            CmafSegmenterConfig::default(),
        ),
        Err(CmafPackagerConfigError::InvalidWindowSegments)
    );
    assert_eq!(
        CmafPackagerConfig::builder().max_packagers(0).build(),
        Err(CmafPackagerConfigError::InvalidMaxPackagers)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .init_timeout(Duration::ZERO)
            .build(),
        Err(CmafPackagerConfigError::InvalidInitTimeout)
    );
    assert_eq!(
        CmafPackagerConfig::builder()
            .block_timeout(Duration::ZERO)
            .build(),
        Err(CmafPackagerConfigError::InvalidBlockTimeout)
    );

    let fmp4_cli_err = rejected(load(
        &[],
        &[("YAM_HTTP_FMP4_MAX_FRAGMENT_DURATION_MS", "0")],
    ));
    let fmp4_lib_err = HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
        max_fragment_duration_ns: 0,
        flush_on_video_frame: true,
    })
    .expect_err("HttpFmp4SessionConfig::try_new must reject 0ns fragment duration");
    assert_eq!(
        fmp4_lib_err,
        HttpFmp4SessionConfigError::InvalidMaxFragmentDuration
    );
    assert_eq!(
        yams_diagnostics::find_source::<HttpFmp4SessionConfigError>(&fmp4_cli_err),
        Some(&fmp4_lib_err)
    );
    assert!(
        fmp4_cli_err
            .public_message()
            .contains(fmp4_lib_err.reason())
    );
    assert!(fmp4_cli_err.public_message().contains("duration_ms=0"));

    // Valid configs preserve exact un-clamped values in both CmafPackagerManager and embedded AppConfig.
    let valid_cmaf = CmafPackagerConfig::builder()
        .window_segments(2)
        .max_packagers(4)
        .build()
        .unwrap();
    let mgr = CmafPackagerManager::new(valid_cmaf.clone());
    assert_eq!(mgr.config().window_segments(), 2);
    assert_eq!(mgr.config().max_packagers(), 4);
    let valid_fmp4 = HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
        max_fragment_duration_ns: 150_000_000,
        flush_on_video_frame: false,
    })
    .unwrap();
    let embedded = load(&[], &[])
        .unwrap()
        .with_cmaf_packager_config(valid_cmaf.clone())
        .with_httpfmp4_config(valid_fmp4);
    assert_eq!(embedded.cmaf_packager, valid_cmaf);
    assert_eq!(embedded.httpfmp4_config, valid_fmp4);
}

#[test]
fn relay_job_input_rejects_unsafe_combinations_and_never_displays_the_remote() {
    const SAMPLE: &str = r#"{"id":"source","direction":"pull","app":"live","stream":"stage","url":"rtmp://host/live/secret-key?token=secret"}"#;
    let accepted = format!("[{SAMPLE}]");
    assert_eq!(
        load(&[], &[("YAM_RELAY_JOBS", &accepted)])
            .unwrap()
            .relays
            .len(),
        1
    );
    for raw in [
        "not-json-secret".to_owned(),
        accepted.replace("live/secret-key", "secret-key"),
        accepted.replace("pull", "unexpected-secret"),
        accepted.replace("rtmp://", "file://"),
        accepted.replace("stage", "../secret"),
        accepted.replace("source", "invalid id"),
        accepted.replace("\"id\"", "\"secret\""),
        format!("[{SAMPLE},{SAMPLE}]"),
        format!("[{SAMPLE},{}]", SAMPLE.replace("source", "second")),
        format!("[{}]", vec![SAMPLE; stream_relay::MAX_JOBS + 1].join(",")),
        format!("[\"{}\"]", "secret".repeat(50_000)),
    ] {
        let error = rejected(load(&[], &[("YAM_RELAY_JOBS", &raw)]));
        let public = error.public_message();
        assert!(
            public.contains("relay.jobs") && public.contains("environment"),
            "{public}"
        );
        assert!(!public.contains("secret") && !format!("{error:?}").contains("secret"));
    }
}

#[test]
fn relay_file_is_overridden_as_one_plan_and_self_dials_fail_before_bind() {
    let path = std::env::temp_dir().join(format!("yam-relays-{}.ini", std::process::id()));
    let raw = r#"[{"id":"source","direction":"pull","app":"live","stream":"copy","url":"rtmp://127.0.0.1:1935/live/secret"}]"#;
    std::fs::write(
        &path,
        format!("[access]\nmode = local-development\n[relay]\njobs = {raw}\n"),
    )
    .unwrap();
    let args = ["--config", path.to_str().unwrap()];
    let file = load(&args, &[]);
    let overridden = load(&args, &[("YAM_RELAY_JOBS", "[]")]);
    std::fs::remove_file(&path).unwrap();
    let file = file.unwrap();
    assert_eq!(file.relays.len(), 1);
    let error = file.validate().unwrap_err();
    let message = error.public_message();
    for expected in ["relay.jobs (file)", "relay.local_listener", "index=0"] {
        assert!(message.contains(expected), "{message}");
    }
    assert!(!error.public_message().contains("secret"));
    let overridden = overridden.unwrap();
    assert!(overridden.relays.is_empty());
    overridden.validate().unwrap();
}

#[test]
fn native_toml_relay_jobs_are_checked_only_if_selected() {
    let path = std::env::temp_dir().join(format!("yam-relays-{}.toml", std::process::id()));
    let args = ["--config", path.to_str().unwrap()];
    std::fs::write(
        &path,
        r#"[[relay.jobs]]
id = "pull"
direction = "pull"
url = "rtsp://127.0.0.1:18554/live/input"
protocol = "rtsp"
rtsp_transport = "udp-fallback-tcp"
app = "live"
stream = "cam"

[[relay.jobs]]
id = "push"
direction = "push"
url = "rtsp://127.0.0.1:21935/live/output"
rtsp_transport = "udp"
app = "live"
stream = "cam"
"#,
    )
    .unwrap();
    let file = load(&args, &[]);
    std::fs::write(&path, "[[relay.jobs]]\nunknown = 'not-a-valid-job'\n").unwrap();
    let rejected_file = load(&args, &[]);
    let overridden = load(&args, &[("YAM_RELAY_JOBS", "[]")]);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(file.unwrap().relays.len(), 2);
    assert!(
        rejected(rejected_file)
            .public_message()
            .contains("relay.syntax")
    );
    assert!(overridden.unwrap().relays.is_empty());
}

#[test]
fn relay_protocol_selection_rejects_conflicts_before_startup() {
    let cfg = |proto: &str, transport: &str| {
        let raw = format!(
            r#"[{{"id":"out","direction":"push","protocol":"{proto}","rtsp_transport":"{transport}","app":"live","stream":"cam","url":"rtsp://host/live/out"}}]"#
        );
        load(&[], &[("YAM_RELAY_JOBS", &raw)])
    };
    for transport in ["tcp", "udp", "udp-fallback-tcp"] {
        assert_eq!(cfg("rtsp", transport).unwrap().relays.len(), 1);
    }
    for (proto, transport) in [("rtmp", "tcp"), ("invalid", "tcp"), ("rtsp", "unknown")] {
        assert!(
            rejected(cfg(proto, transport))
                .public_message()
                .contains("relay.jobs")
        );
    }
}

#[test]
fn relay_http_directions_and_upload_options_are_validated_per_route() {
    let cfg = |protocol: &str, direction: &str, method: Option<&str>| {
        let mut job = serde_json::json!({
            "id": "one", "protocol": protocol, "direction": direction,
            "url":"https://example.org/signed?key=hidden", "app":"live", "stream":"cam"
        });
        if let Some(method) = method {
            job["cmaf_method"] = method.into();
        }
        let raw = serde_json::json!([job]).to_string();
        load(&[], &[("YAM_RELAY_JOBS", &raw)])
    };
    for protocol in ["httpflv", "httpfmp4", "hls", "dash", "whep"] {
        assert_eq!(cfg(protocol, "pull", None).unwrap().relays.len(), 1);
        assert!(cfg(protocol, "push", None).is_err());
        assert!(cfg(protocol, "pull", Some("post")).is_err());
    }
    for method in [None, Some("post"), Some("put")] {
        assert_eq!(cfg("cmaf", "push", method).unwrap().relays.len(), 1);
    }
    assert!(cfg("cmaf", "pull", None).is_err());
    assert!(cfg("cmaf", "push", Some("get")).is_err());
    assert_eq!(cfg("whip", "push", None).unwrap().relays.len(), 1);
    assert!(cfg("whip", "pull", None).is_err());
    assert!(cfg("whip", "push", Some("post")).is_err());
}

#[test]
fn whep_offer_mode_only_applies_to_whep() {
    let cfg = |protocol: &str, mode: &str| {
        let raw = serde_json::json!([{
            "id": "one", "protocol": protocol, "whep_mode": mode, "direction": "pull",
            "url":"https://example.org/signed?key=hidden", "app":"live", "stream":"cam"
        }])
        .to_string();
        load(&[], &[("YAM_RELAY_JOBS", &raw)])
    };
    for mode in ["client-offer", "server-offer"] {
        assert_eq!(cfg("whep", mode).unwrap().relays.len(), 1);
        assert!(cfg("hls", mode).is_err());
    }
    assert!(cfg("whep", "unknown").is_err());
}

#[test]
fn moq_relay_options_and_udp_listener_are_checked_before_dialing() {
    let job = serde_json::json!({
        "id":"edge", "direction":"push", "app":"live", "stream":"cam",
        "url":"https://127.0.0.1:4443/moq/live/private-name", "protocol":"moq-wt",
        "moq_publish_mode":"announce", "moq_token":"private-token",
        "moq_cert_sha256_hashes":["AB".repeat(32), "ef".repeat(32)]
    });
    let cfg = |job: &serde_json::Value, moq: &str| {
        let raw = serde_json::json!([job]).to_string();
        load(
            &[],
            &[
                ("YAM_ACCESS_MODE", "local-development"),
                ("YAM_MOQ_ENABLE", moq),
                ("YAM_MOQ_PORT", "4443"),
                ("YAM_MOQ_OBJECT_RELAY_PORT", "4444"),
                ("YAM_HTTP_PORT", "4443"),
                ("YAM_RELAY_JOBS", &raw),
            ],
        )
    };
    cfg(&job, "false").unwrap().validate().unwrap();
    let err = cfg(&job, "true").unwrap().validate().unwrap_err();
    for field in [
        "relay.local_listener",
        "index=0",
        "relay.jobs (environment)",
    ] {
        assert!(
            err.public_message().contains(field),
            "{}",
            err.public_message()
        );
    }
    assert!(!format!("{err:?} {}", err.public_message()).contains("private-"));
    let mut raw = job.clone();
    raw["url"] = "moqt://127.0.0.1/moq/live/cam".into();
    raw["protocol"] = "moq-quic".into();
    raw["moq_publish_mode"] = "publish".into();
    cfg(&raw, "false").unwrap().validate().unwrap();
    for (mut candidate, scheme) in [(raw, "moqt"), (job.clone(), "https")] {
        candidate["url"] = format!("{scheme}://127.0.0.1:4444/moq/live/cam").into();
        cfg(&candidate, "false").unwrap().validate().unwrap();
        let mut config = cfg(&candidate, "true").unwrap();
        let err = config.validate().unwrap_err();
        assert!(err.public_message().contains("relay.local_listener"));
        // Recheck the OS-assigned port after a dynamic bind.
        config.moq_server.config.object_relay_port = Some(0);
        config.validate().unwrap();
        let moq = config.moq().unwrap();
        let err = config
            .check_moq_listeners(moq.address, moq.port, Some(4444))
            .unwrap_err();
        assert!(err.public_message().contains("relay.local_listener"));
    }
    for (key, value) in [
        ("direction", serde_json::json!("pull")),
        ("protocol", serde_json::json!("moq-quic")),
        ("protocol", serde_json::json!("whip")),
        ("moq_publish_mode", serde_json::json!("invalid")),
        ("moq_token", serde_json::json!("")),
        ("moq_token", serde_json::json!("x".repeat(8193))),
        ("moq_cert_sha256_hashes", serde_json::json!([])),
        (
            "moq_cert_sha256_hashes",
            serde_json::json!(["00".repeat(32), "gg".repeat(32)]),
        ),
        (
            "moq_cert_sha256_hashes",
            serde_json::json!(["ab".repeat(31)]),
        ),
        (
            "moq_cert_sha256_hashes",
            serde_json::json!(vec!["ab".repeat(32); 17]),
        ),
    ] {
        let mut invalid = job.clone();
        invalid[key] = value;
        let err = rejected(cfg(&invalid, "false"));
        assert!(err.public_message().contains("relay.jobs"));
        assert!(!format!("{err:?} {}", err.public_message()).contains("private-"));
    }
}

#[test]
fn ini_toml_and_environment_preserve_the_same_nested_json() {
    const RAW: &str = r#"[{"id":"cam","direction":"pull","app":"live","stream":"\u76f4\u64ad","url":"rtmp://host/live/camera?sig=a\u0026b=2"}]"#;
    let parse = |file: Option<&std::path::Path>| {
        let mut args = vec!["yam_server"];
        if let Some(path) = file {
            args.extend(["--config", path.to_str().unwrap()]);
        }
        let cli = AppCli::try_parse_from(args).unwrap();
        let raw = input::RawAppConfig::load(cli, |name| {
            (file.is_none() && name == "YAM_RELAY_JOBS").then(|| RAW.into())
        })
        .unwrap();
        raw.relay_plan().unwrap();
        serde_json::from_str::<serde_json::Value>(raw.value("relay.jobs").unwrap()).unwrap()
    };
    let expected = parse(None);
    assert_eq!(expected[0]["stream"], "直播");
    assert_eq!(expected[0]["url"], "rtmp://host/live/camera?sig=a&b=2");
    for (ext, jobs) in [("ini", RAW.to_owned()), ("toml", format!("'{RAW}'"))] {
        let path = std::env::temp_dir().join(format!("yam-escapes-{}.{ext}", std::process::id()));
        std::fs::write(&path, format!("[relay]\njobs = {jobs}\n")).unwrap();
        let actual = parse(Some(&path));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(actual, expected);
    }
}

#[test]
fn relay_self_dial_identifies_task_and_winning_source_without_disclosing_url() {
    let raw = r#"[{"id":"a","direction":"pull","app":"live","stream":"one","url":"rtmp://host/live/ok"},{"id":"b","direction":"pull","app":"live","stream":"two","url":"rtmp://127.0.0.1:1935/live/private"}]"#;
    let config = load(&[], &[("YAM_RELAY_JOBS", raw)]).unwrap();
    let check = |cfg: &AppConfig, origin: &str| {
        let message = cfg
            .check_relay_listener(stream_relay::RelayListener::Tcp(
                "127.0.0.1:1935".parse().unwrap(),
            ))
            .unwrap_err()
            .public_message();
        assert!(
            message.contains(origin) && message.contains("index=1"),
            "{message}"
        );
        assert!(
            !message.contains("private") && !message.contains("127.0.0.1"),
            "{message}"
        );
    };
    check(&config, "environment");
    check(
        &load(&[], &[]).unwrap().with_relays(config.relays),
        "embedded",
    );
}

#[test]
fn rist_simple_mode_checks_relay_collision_on_rtcp_port_plus_one() {
    let raw = r#"[{"id":"rist-loop","direction":"pull","app":"live","stream":"cam","url":"rist://127.0.0.1:5001/live/cam?profile=0"}]"#;
    let err = load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_RIST_ENABLE", "true"),
            ("YAM_RIST_PROFILE", "simple"),
            ("YAM_RIST_PORT", "5000"),
            ("YAM_RELAY_JOBS", raw),
        ],
    )
    .unwrap()
    .validate()
    .unwrap_err();
    let msg = err.public_message();
    assert!(
        msg.contains("relay.jobs") && msg.contains("index=0"),
        "{msg}"
    );

    // Main profile uses only port 5000, so targeting 5001 is allowed.
    load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_RIST_ENABLE", "true"),
            ("YAM_RIST_PROFILE", "main"),
            ("YAM_RIST_PORT", "5000"),
            ("YAM_RELAY_JOBS", raw),
        ],
    )
    .unwrap()
    .validate()
    .unwrap();
}

#[test]
fn relay_write_opt_in_is_local_only_and_manual_templates_cannot_target_listeners() {
    let error = rejected(load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "public-playback"),
            ("YAM_ACCESS_LOCAL_RELAY_CONTROL", "true"),
        ],
    ));
    assert!(
        error
            .public_message()
            .contains("access.local_relay_control")
    );
    let error = load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_HTTP_PORT", "8181"),
            (
                "YAM_RELAY_JOBS",
                r#"[{"id":"source","activation":"manual","direction":"pull","app":"live","stream":"cam","url":"http://127.0.0.1:8181/live/secret"}]"#,
            ),
        ],
    )
    .unwrap()
    .validate()
    .unwrap_err();
    assert!(error.public_message().contains("relay.jobs"));
    assert!(!error.public_message().contains("secret"));
}

#[test]
fn on_demand_routes_require_a_pull_and_a_bounded_idle_deadline() {
    let job = r#"[{"id":"source","activation":"on-demand","direction":"pull","app":"live","stream":"cam","url":"rtmp://example.org/live/cam"}]"#;
    for value in ["1", "3600000"] {
        assert_eq!(
            load(
                &[],
                &[
                    ("YAM_RELAY_JOBS", job),
                    ("YAM_RELAY_IDLE_TIMEOUT_MS", value)
                ]
            )
            .unwrap()
            .relays
            .len(),
            1
        );
    }
    for value in ["0", "3600001", "-1"] {
        let error = rejected(load(&[], &[("YAM_RELAY_IDLE_TIMEOUT_MS", value)]));
        assert!(
            error.public_message().contains("relay.idle_timeout_ms"),
            "{}",
            error.public_message()
        );
    }
    let push = job.replace("pull", "push");
    let error = rejected(load(&[], &[("YAM_RELAY_JOBS", &push)]));
    assert!(error.public_message().contains("relay.jobs"));
}

#[test]
fn srt_and_rist_config_validation_and_passphrase_redaction() {
    let secret = "very-secret-srt-passphrase";
    let cfg = load(
        &[],
        &[
            ("YAM_SRT_ENABLE", "true"),
            ("YAM_SRT_ADDRESS", "127.0.0.1"),
            ("YAM_SRT_PORT", "9100"),
            ("YAM_SRT_PASSPHRASE", secret),
            ("YAM_SRT_PBKEYLEN", "32"),
            ("YAM_RIST_ENABLE", "true"),
            ("YAM_RIST_ADDRESS", "127.0.0.1"),
            ("YAM_RIST_PORT", "9102"),
            ("YAM_RIST_PROFILE", "simple"),
            ("YAM_RIST_MODE", "egress"),
        ],
    )
    .unwrap();
    let srt = cfg.srt().expect("srt enabled");
    assert_eq!(srt.port, 9100);
    assert_eq!(srt.key_len, srt_formats::KmKeyLen::Aes256);
    assert!(srt.require_encryption);
    assert!(!format!("{srt:?}").contains(secret));

    let rist = cfg.rist().expect("rist enabled");
    assert_eq!(rist.port, 9102);
    assert_eq!(rist.profile, rist_proto::RistProfile::Simple);
    assert_eq!(rist.mode, rist_server::RistServerMode::Egress);

    // Also verify all registered [srt_server] and [rist_server] file keys load cleanly.
    let path = std::env::temp_dir().join(format!("yam-srt-rist-{}.toml", std::process::id()));
    std::fs::write(
        &path,
        r#"[srt_server]
enable = true
address = "127.0.0.1"
port = 9200
default_app = "ingest"
default_stream = "main"
passphrase = "file-secret-passphrase"
require_encryption = true
pbkeylen = 24
latency_ms = 120
max_sessions = 16
idle_timeout_ms = 5000
tlpktdrop = false

[rist_server]
enable = true
address = "127.0.0.1"
port = 9202
profile = "main"
mode = "ingest"
app = "rist"
stream = "cam"
virt_dst_port = 1968
buffer_ms = 300
max_sessions = 8
idle_timeout_ms = 6000
"#,
    )
    .unwrap();
    let file_cfg = load(&["--config", path.to_str().unwrap()], &[]);
    let _ = std::fs::remove_file(&path);
    let file_cfg = file_cfg.unwrap();
    let file_srt = file_cfg.srt().expect("file srt enabled");
    assert_eq!(file_srt.port, 9200);
    assert_eq!(file_srt.default_app, "ingest");
    assert_eq!(file_srt.default_stream.as_deref(), Some("main"));
    assert_eq!(file_srt.key_len, srt_formats::KmKeyLen::Aes192);
    assert_eq!(file_srt.latency_ms, 120);
    assert_eq!(file_srt.max_sessions, 16);
    assert_eq!(file_srt.idle_timeout, Duration::from_millis(5000));
    assert!(!file_srt.tlpktdrop);
    assert!(!format!("{file_srt:?}").contains("file-secret-passphrase"));
    let file_rist = file_cfg.rist().expect("file rist enabled");
    assert_eq!(file_rist.port, 9202);
    assert_eq!(file_rist.profile, rist_proto::RistProfile::Main);
    assert_eq!(file_rist.mode, rist_server::RistServerMode::Ingest);
    assert_eq!(file_rist.app, "rist");
    assert_eq!(file_rist.stream, "cam");
    assert_eq!(file_rist.virt_dst_port, 1968);
    assert_eq!(file_rist.buffer_ms, 300);
    assert_eq!(file_rist.max_sessions, 8);
    assert_eq!(file_rist.idle_timeout, Duration::from_millis(6000));

    let bad = rejected(load(
        &[],
        &[("YAM_SRT_ENABLE", "true"), ("YAM_SRT_PASSPHRASE", "short")],
    ));
    assert!(!bad.public_message().contains("short"));

    let bad_enc = rejected(load(
        &[],
        &[
            ("YAM_SRT_ENABLE", "true"),
            ("YAM_SRT_REQUIRE_ENCRYPTION", "true"),
        ],
    ));
    assert!(bad_enc.public_message().contains("srt_server"));
}

#[test]
fn tls_endpoints_reject_partial_pairs_and_non_loopback_local_dev_without_leaking_paths() {
    for (service, cert_flag, key_flag, cert_env, key_env) in [
        (
            "rtmps_server",
            "--rtmps-cert-path",
            "--rtmps-key-path",
            "YAM_RTMPS_CERT_PATH",
            "YAM_RTMPS_KEY_PATH",
        ),
        (
            "rtsps_server",
            "--rtsps-cert-path",
            "--rtsps-key-path",
            "YAM_RTSPS_CERT_PATH",
            "YAM_RTSPS_KEY_PATH",
        ),
        (
            "https_server",
            "--https-cert-path",
            "--https-key-path",
            "YAM_HTTPS_CERT_PATH",
            "YAM_HTTPS_KEY_PATH",
        ),
    ] {
        for (args, env) in [
            (vec![cert_flag, "PRIVATE_CERT_PATH"], vec![]),
            (vec![key_flag, "PRIVATE_KEY_PATH"], vec![]),
            (vec![], vec![(cert_env, "PRIVATE_CERT_PATH")]),
            (vec![], vec![(key_env, "PRIVATE_KEY_PATH")]),
        ] {
            let err = rejected(load(&args, &env));
            assert!(err.to_string().contains(service), "{err}");
            assert!(
                yams_diagnostics::find_source::<server_utils::tls::InvalidCertificatePair>(&err)
                    .is_some()
            );
            assert_eq!(err.reason().code(), "tls.certificate_pair");
            assert!(!format!("{err} {err:?} {}", err.public_message()).contains("PRIVATE_"));
        }
    }

    for (protocol, enable_env, addr_env) in [
        ("rtmps", "YAM_RTMPS_ENABLE", "YAM_RTMPS_ADDRESS"),
        ("rtsps", "YAM_RTSPS_ENABLE", "YAM_RTSPS_ADDRESS"),
        ("https", "YAM_HTTPS_ENABLE", "YAM_HTTPS_ADDRESS"),
    ] {
        let cfg = load(
            &[],
            &[
                ("YAM_ACCESS_MODE", "local-development"),
                ("YAM_HTTP_ENABLE", "false"),
                ("YAM_RTMP_ENABLE", "false"),
                ("YAM_RTSP_ENABLE", "false"),
                (enable_env, "true"),
                (addr_env, "0.0.0.0"),
            ],
        )
        .unwrap();
        let err = cfg.admission().unwrap_err();
        let msg = err.public_message();
        assert!(msg.contains(&format!("protocol={protocol}")), "{msg}");
    }

    let cfg = load(
        &["--https-enable", "true", "--https-http3-enable", "true"],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_HTTP_ENABLE", "false"),
            ("YAM_RTMP_ENABLE", "false"),
            ("YAM_RTSP_ENABLE", "false"),
            ("YAM_WEBRTC_ENABLE", "true"),
            ("YAM_HTTPS_ADDRESS", "127.0.0.1"),
            ("YAM_WEBRTC_ADDRESS", "127.0.0.1"),
        ],
    )
    .unwrap();
    cfg.admission().unwrap();
}

#[tokio::test]
async fn webrtc_ice_ca_cert_preflight_rejects_conflicts_missing_empty_and_malformed_pem() {
    let dir = std::env::temp_dir().join(format!("yams-ice-ca-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let empty_path = dir.join("empty.pem");
    let bad_path = dir.join("PRIVATE_CA_PATH.pem");
    let missing_path = dir.join("PRIVATE_MISSING.pem");
    std::fs::write(&empty_path, b"").unwrap();
    std::fs::write(
        &bad_path,
        b"-----BEGIN CERTIFICATE-----\nPRIVATE_CA_SECRET\n-----END CERTIFICATE-----\n",
    )
    .unwrap();

    let conflict = rejected(load(
        &[
            "--webrtc-ice-insecure",
            "true",
            "--webrtc-ice-ca-cert",
            bad_path.to_str().unwrap(),
        ],
        &[],
    ));
    assert!(conflict.to_string().contains("webrtc_server.ice_ca_cert"));
    assert!(!format!("{conflict:?} {}", conflict.public_message()).contains("PRIVATE_"));

    for path in [&missing_path, &empty_path, &bad_path] {
        // Synchronous TryFrom<RawAppConfig> performs no filesystem I/O.
        let cfg = load(&["--webrtc-ice-ca-cert", path.to_str().unwrap()], &[]).unwrap();
        let err = cfg.prepare_webrtc_ice_tls().await.unwrap_err();
        assert!(err.to_string().contains("webrtc_server.ice_ca_cert"));
        assert!(!format!("{err} {err:?} {}", err.public_message()).contains("PRIVATE_"));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[allow(deprecated)]
#[tokio::test]
async fn mismatched_tls_key_pair_fails_preflight_without_leaking_key_material() {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert_a = server_utils::tls::ValidatedCertBundle::generate_ephemeral(
        &provider,
        "Test A",
        &["localhost".to_owned()],
        1,
    )
    .unwrap();
    let key_b = server_utils::tls::ValidatedCertBundle::generate_ephemeral(
        &provider,
        "Test B",
        &["localhost".to_owned()],
        1,
    )
    .unwrap();
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let cert_pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        b64.encode(&cert_a.dtls_certificate().certificate)
    );
    let key_pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        b64.encode(&key_b.dtls_certificate().private_key)
    );
    let err = server_utils::tls::ValidatedCertBundle::from_pem_slices(
        cert_pem.as_bytes(),
        key_pem.as_bytes(),
        &provider,
    )
    .unwrap_err();
    assert!(matches!(
        err,
        server_utils::tls::ServerTlsError::KeyMismatch(_)
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&err);
    assert_eq!(report.code(), "tls.key_mismatch");
    let rendered = format!("{err} {err:?} {report}");
    assert!(!rendered.contains("BEGIN PRIVATE KEY"));
    assert!(!rendered.contains(&b64.encode(&key_b.dtls_certificate().private_key)));
}

#[test]
fn cmaf_cenc_and_vod_config_validate_and_redact_secret_key() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = load(
        &[],
        &[
            ("YAM_ACCESS_MODE", "local-development"),
            ("YAM_HTTP_CMAF_CENC_SCHEME", "cenc"),
            (
                "YAM_HTTP_CMAF_CENC_KID",
                "10203040-5060-7080-90a0-b0c0d0e0f001",
            ),
            (
                "YAM_HTTP_CMAF_CENC_KEY_HEX",
                "deadbeef0102030405060708090a0b0c",
            ),
            ("YAM_HTTP_VOD_ROOT_DIR", dir.path().to_str().unwrap()),
            ("YAM_HTTP_VOD_RECORD_LIVE_CMAF", "true"),
        ],
    )
    .unwrap();
    assert!(cfg.cmaf_packager.cenc().is_some());
    assert!(cfg.vod_archive.as_ref().unwrap().record_live_cmaf());
    assert!(!format!("{:?}", cfg.cmaf_packager).contains("deadbeef"));

    // Invalid key material never appears in error messages.
    let err = rejected(load(
        &[],
        &[
            ("YAM_HTTP_CMAF_CENC_SCHEME", "cenc"),
            (
                "YAM_HTTP_CMAF_CENC_KID",
                "10203040-5060-7080-90a0-b0c0d0e0f001",
            ),
            ("YAM_HTTP_CMAF_CENC_KEY_HEX", "SUPER_SECRET_INVALID_KEY"),
        ],
    ));
    assert!(!format!("{err} {err:?}").contains("SUPER_SECRET"));

    // VOD options without vod_root_dir fail closed.
    assert!(load(&[], &[("YAM_HTTP_VOD_RECORD_LIVE_CMAF", "true")]).is_err());
}

#[test]
fn rtsp_multicast_accepts_nested_toml_section_and_env_vars_and_rejects_unknown_keys() {
    let path = std::env::temp_dir().join(format!("yam-mcast-{}.toml", std::process::id()));
    let args = ["--config", path.to_str().unwrap()];
    std::fs::write(
        &path,
        r#"[rtsp_server]
enable = true
port = 18554

[rtsp_server.multicast]
enable = true
base_group = "239.255.88.10"
group_count = 4
base_port = 20000
ttl = 2
interface = "127.0.0.1"
loopback = true
"#,
    )
    .unwrap();
    let cfg = load(&args, &[]).unwrap();
    assert!(cfg.rtsp_multicast.is_some());
    let mut secure_only = cfg;
    secure_only.access = Some(server_utils::auth::AdmissionService::local_development());
    secure_only.rtsp_server.enable = false;
    secure_only.rtsps_server.enable = true;
    let err = secure_only.validate().unwrap_err();
    assert!(
        matches!(err, AppError::InvalidConfig{ref field,..} if field=="rtsp_server.multicast.enable"),
        "{err:?}"
    );

    assert!(err.public_message().contains("local-development"));
    secure_only.access = Some(
        server_utils::auth::AdmissionService::public_playback(vec![
            server_utils::auth::PlayIntent {
                stream: stream_types::StreamIdentifier::new("live".into(), "viewer".into())
                    .unwrap(),
                options: Default::default(),
            },
        ])
        .unwrap(),
    );
    assert!(
        secure_only
            .validate()
            .unwrap_err()
            .public_message()
            .contains("plain RTSP")
    );

    // Environment variable uses underscores for nested dotted keys.
    let disabled = load(&args, &[("YAM_RTSP_MULTICAST_ENABLE", "false")]).unwrap();
    assert!(disabled.rtsp_multicast.is_none());

    // Unknown key inside [rtsp_server.multicast] is rejected with the full dotted path.
    std::fs::write(
        &path,
        r#"[rtsp_server]
enable = true

[rtsp_server.multicast]
enable = true
bogus = 1
"#,
    )
    .unwrap();
    let err = rejected(load(&args, &[]));
    std::fs::remove_file(&path).unwrap();
    assert!(
        err.public_message().contains("rtsp_server.multicast.bogus"),
        "{}",
        err.public_message()
    );
}

#[test]
fn monitoring_urls_reject_unsafe_schemes_and_embedded_credentials() {
    for (flag, env_key) in [
        ("--prometheus-url", "YAM_PROMETHEUS_URL"),
        ("--grafana-url", "YAM_GRAFANA_URL"),
        ("--grafana-embed-url", "YAM_GRAFANA_EMBED_URL"),
        ("--jaeger-url", "YAM_JAEGER_URL"),
    ] {
        for bad in [
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "http://admin:secret@127.0.0.1:3000",
        ] {
            let err = rejected(load(&[flag, bad], &[]));
            assert!(
                !err.public_message().contains("secret"),
                "{env_key} leaked credential: {}",
                err.public_message()
            );
        }
        let ok = load(&[flag, "https://obs.example.com/panel?kiosk=1"], &[]);
        assert!(ok.is_ok(), "{env_key} rejected valid https URL");
        let empty = load(&[flag, ""], &[]);
        assert!(empty.is_ok(), "{env_key} rejected empty value");
    }
}
