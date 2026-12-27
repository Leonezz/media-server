use std::{
    io::{self, Write},
    net::IpAddr,
    path::PathBuf,
    process::ExitCode,
};
use stun_client::{
    config::AppConfig,
    errors::{AppError, AppResult},
};
use time::macros::format_description;
use tracing_subscriber::{
    EnvFilter, fmt::time::LocalTime, layer::SubscriberExt, util::SubscriberInitExt,
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            // No remaining sink if stderr itself is closed. Preserve failure status.
            let _ = writeln!(
                io::stderr().lock(),
                "stun_client failed: {}",
                error.public_message()
            );
            ExitCode::FAILURE
        }
    }
}

async fn run() -> AppResult<()> {
    let app = clap::builder::Command::new("stun client")
        .version("0.1.0")
        .author("zhuwenq <zhuwenqa@outlook.com>")
        .about("a simple stun client tool")
        .arg(
            clap::Arg::new("server")
                .help("stun server address in addr:port format")
                .long("server")
                .value_parser(clap::builder::NonEmptyStringValueParser::new())
                .default_value("stun.l.google.com:19302"),
        )
        .arg(
            clap::Arg::new("protocol")
                .help("tcp or udp to use")
                .long("protocol")
                .value_parser([
                    clap::builder::PossibleValue::new("tcp").help("use tcp"),
                    clap::builder::PossibleValue::new("udp").help("use udp"),
                ])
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
            clap::Arg::new("tls")
                .help("use STUNS (TLS over TCP / DTLS over UDP); enabled automatically for stuns: URIs")
                .long("tls")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("ca-cert")
                .help("custom PEM CA certificate file for STUNS verification")
                .long("ca-cert")
                .value_parser(clap::value_parser!(PathBuf)),
        )
        .arg(
            clap::Arg::new("insecure")
                .help("skip STUNS certificate chain verification (local development only)")
                .long("insecure")
                .action(clap::ArgAction::SetTrue),
        )
        .arg(
            clap::Arg::new("server-name")
                .help("override TLS/DTLS server name verification for STUNS")
                .long("server-name")
                .value_parser(clap::builder::NonEmptyStringValueParser::new()),
        )
        .arg(
            clap::Arg::new("loglevel")
                .help("log level: trace/debug/info/warn/error/none")
                .value_parser(["trace", "debug", "info", "warn", "error", "none"])
                .default_value("none")
                .long("loglevel"),
        );
    let matches = app.get_matches();
    let protocol = matches.get_one::<String>("protocol").unwrap().parse()?;
    let config = AppConfig {
        protocol,
        server: matches.get_one::<String>("server").unwrap().to_owned(),
        local_addr: matches.get_one::<IpAddr>("localaddr").unwrap().to_owned(),
        local_port: matches.get_one::<u16>("localport").unwrap().to_owned(),
        tls: matches.get_flag("tls"),
        ca_cert: matches.get_one::<PathBuf>("ca-cert").cloned(),
        insecure: matches.get_flag("insecure"),
        server_name: matches.get_one::<String>("server-name").cloned(),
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
        tracing_subscriber::fmt()
            .with_timer(LocalTime::new(format_description!(
                "[hour]:[minute]:[second]"
            )))
            .with_env_filter(observability::env_filter_or(|| {
                EnvFilter::new(loglevel.to_string())
            }))
            .compact()
            .with_ansi(true)
            .with_writer(io::stderr)
            .log_internal_errors(false)
            .finish()
            .with(tracing_subscriber::filter::filter_fn(
                observability::allow_transport_log,
            ))
            .try_init()
            .at(AppError::Logger)?;
    }
    if let Some(addr) = stun_client::app_run(config, tokio::signal::ctrl_c()).await? {
        let mut output = io::stdout().lock();
        writeln!(
            output,
            "bind test success, mapped address: [{}]:{}",
            addr.ip(),
            addr.port()
        )
        .ctx(AppError::Report, |e| {
            frame!("stun.write_report").with_reason(e.diagnostic())
        })?;
        output.flush().ctx(AppError::Report, |e| {
            frame!("stun.flush_report").with_reason(e.diagnostic())
        })?;
    }
    Ok(())
}
