use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::EnvFilter;

use crate::config;

pub(crate) fn init_logging() -> Option<WorkerGuard> {
    let logs_dir = match config::logs_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("Failed to resolve logs directory: {err}");
            return None;
        }
    };

    let file_appender = match RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .max_log_files(2)
        .filename_prefix("app")
        .filename_suffix("log")
        .build(&logs_dir)
    {
        Ok(appender) => appender,
        Err(err) => {
            eprintln!("Failed to initialize rolling log appender: {err}");
            return None;
        }
    };

    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::fmt()
        .with_writer(non_blocking)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();

    Some(guard)
}
