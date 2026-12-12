use time::macros::format_description;
use tracing::Dispatch;
use tracing_appender::rolling::Rotation;
use tracing_subscriber::fmt::time::LocalTime;

pub fn setup_logger_with_observability(
    config: &yam_server::config::LoggerSection,
    event_layer: observability::EventRingLayer,
    otlp_layer: observability::OtlpTraceLayer,
) -> Result<(), &'static str> {
    use tracing_subscriber::{EnvFilter, Layer, layer::SubscriberExt};
    let log_writer = tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("yam.log")
        .build(&config.dir)
        .map_err(|_| "cannot open log directory for writing")?;
    let filter = EnvFilter::new(format!("{},hyper=off", config.level));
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
    tracing::dispatcher::set_global_default(Dispatch::new(subscriber))
        .map_err(|_| "global logger already installed")
}
