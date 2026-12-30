use logger::LoggerError;
use std::{net::IpAddr, path::PathBuf, process::ExitCode};
use stun_server::config::AppConfig;
use time::macros::format_description;
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};

mod logger;
mod service;
mod shutdown;
#[tokio::main]
async fn main() -> ExitCode {
    let app = clap::builder::Command::new("stun server")
        .version("0.1.0")
        .author("zhuwenq <zhuwenqa@outlook.com>")
        .about("a simple stun server tool")
        .arg(
            clap::Arg::new("protocol")
                .help("tcp or udp to use")
                .long("protocol")
                .value_parser(["tcp", "udp"])
                .default_value("udp"),
        )
        .arg(
            clap::Arg::new("family")
                .help("ip family, v4 for ipv4 or v6 for ipv6")
                .long("family")
                .value_parser([
                    clap::builder::PossibleValue::new("v4").help("use ipv4"),
                    clap::builder::PossibleValue::new("v6").help("use ipv6"),
                ])
                .default_value("v4"),
        )
        .arg(
            clap::Arg::new("localaddr")
                .help("local address used for stun transaction")
                .long("localaddr")
                .value_parser(clap::value_parser!(IpAddr))
                .default_value_ifs([("family", "v4", "0.0.0.0"), ("family", "v6", "::")]),
        )
        .arg(
            clap::Arg::new("localport")
                .help("local port used for stun transaction")
                .long("localport")
                .value_parser(
                    clap::builder::RangedI64ValueParser::<u16>::new()
                        .range(u16::MIN as i64..=u16::MAX as i64),
                )
                .default_value("0"),
        )
        .arg(
            clap::Arg::new("tls-cert")
                .help("optional PEM certificate chain for STUNS (TLS over TCP / DTLS over UDP)")
                .long("tls-cert")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            clap::Arg::new("tls-key")
                .help("optional PEM private key matching --tls-cert")
                .long("tls-key")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            clap::Arg::new("loglevel")
                .help("log level: trace/debug/info/warn/error/none")
                .value_parser(["trace", "debug", "info", "warn", "error", "none"])
                .default_value("none")
                .long("loglevel"),
        );

    let matches = app.get_matches();
    let config = AppConfig {
        protocol: matches
            .get_one::<String>("protocol")
            .unwrap()
            .parse()
            .expect("clap validates the transport"),
        local_addr: matches.get_one::<IpAddr>("localaddr").unwrap().to_owned(),
        local_port: matches.get_one::<u16>("localport").unwrap().to_owned(),
        tls_cert: matches.get_one::<PathBuf>("tls-cert").cloned(),
        tls_key: matches.get_one::<PathBuf>("tls-key").cloned(),
    };

    let loglevel = if let Some(level) = matches.get_one::<String>("loglevel") {
        if level.eq("none") {
            None
        } else {
            level.parse::<tracing::Level>().ok()
        }
    } else {
        None
    };
    if let Some(loglevel) = loglevel {
        let registry = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_timer(LocalTime::new(format_description!(
                        "[hour]:[minute]:[second]"
                    )))
                    .compact()
                    .with_ansi(true)
                    .log_internal_errors(false),
            )
            .with(observability::env_filter_or(|| {
                EnvFilter::new(loglevel.to_string())
            }))
            .with(tracing_subscriber::filter::filter_fn(
                observability::allow_transport_log,
            ));

        if let Err(error) = registry.try_init() {
            let error = LoggerError::from(error);
            crate::logger::stderr(format_args!(
                "stun_server log initialization failed: {}",
                error.public_message()
            ));
            return ExitCode::FAILURE;
        }
    }
    service::run("stun_server", |stop| stun_server::app_run(config, stop)).await
}
