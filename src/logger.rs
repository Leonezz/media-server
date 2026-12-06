use std::{env, path::PathBuf};

use config::{Environment, File};
use serde::Deserialize;
use time::macros::format_description;
use tracing::Dispatch;
use tracing_appender::rolling::Rotation;
use tracing_subscriber::fmt::time::LocalTime;

use crate::errors::{AppError, AppResult};

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct LoggerConfig {
    pub level: String,
    pub dir: PathBuf,
}

impl Default for LoggerConfig {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
            dir: "./logs/".into(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct LoggerConfigFileWrapper {
    #[serde(default)]
    logger: LoggerConfig,
}

#[allow(dead_code)]
pub fn read_logger_config(path: Option<String>) -> AppResult<LoggerConfig> {
    let config_path_composed = path.or_else(|| env::var("YAM_CONFIG").ok());
    let Some(cfg_file) = config_path_composed else {
        return Err(AppError::ConfigNotFound("no config provided".to_owned()));
    };
    let result = config::Config::builder()
        .add_source(File::with_name(cfg_file.as_str()))
        .add_source(
            Environment::with_prefix("YAM")
                .prefix_separator("_")
                .separator("__"),
        )
        .build()?;
    let wrapper: LoggerConfigFileWrapper = result.try_deserialize()?;
    Ok(wrapper.logger)
}

#[allow(dead_code)]
pub fn setup_logger(env_filter: String, config: LoggerConfig) {
    use tracing_subscriber::EnvFilter;
    let log_writer =
        tracing_appender::rolling::RollingFileAppender::new(Rotation::DAILY, config.dir, "yam.log");
    let subscriber = tracing_subscriber::fmt()
        .with_timer(LocalTime::new(format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second] [unix_timestamp]"
        )))
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or(EnvFilter::new(env_filter)))
        .compact()
        .with_ansi(true)
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(false)
        .with_target(false)
        .with_writer(log_writer)
        .finish();
    tracing::dispatcher::set_global_default(Dispatch::new(subscriber)).unwrap();
}

#[allow(dead_code)]
pub fn setup_logger_with_observability(
    env_filter: String,
    config: LoggerConfig,
    event_layer: observability::EventRingLayer,
    otlp_layer: observability::OtlpTraceLayer,
) {
    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt};
    let log_writer =
        tracing_appender::rolling::RollingFileAppender::new(Rotation::DAILY, config.dir, "yam.log");
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(env_filter));
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_timer(LocalTime::new(format_description!(
            "[year]-[month]-[day] [hour]:[minute]:[second] [unix_timestamp]"
        )))
        .compact()
        .with_ansi(true)
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(false)
        .with_target(false)
        .with_writer(log_writer)
        .with_filter(filter);

    let subscriber = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(event_layer)
        .with(otlp_layer);
    tracing::dispatcher::set_global_default(Dispatch::new(subscriber)).unwrap();
}

#[allow(dead_code)]
pub fn parse_log_level(level: &str) -> AppResult<tracing::Level> {
    match level.to_lowercase().as_str() {
        "trace" => Ok(tracing::Level::TRACE),
        "debug" => Ok(tracing::Level::DEBUG),
        "info" => Ok(tracing::Level::INFO),
        "warn" => Ok(tracing::Level::WARN),
        "error" => Ok(tracing::Level::ERROR),
        _ => Err(AppError::LogLevelNotValid(level.to_owned())),
    }
}

#[allow(dead_code)]
pub fn validate_log_path(path: PathBuf) -> AppResult<()> {
    if path.into_os_string().is_empty() {
        return Err(AppError::LogPathNotValid("path is empty".to_owned()));
    }

    Ok(())
}
