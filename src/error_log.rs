use chrono::Utc;
use std::{
    fmt::Display,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

const ERROR_LOG_FILE_NAME: &str = "cleaver-errors.log";
const INFO_LOG_FILE_NAME: &str = "cleaver-info.log";

static ERROR_LOG_LOCK: Mutex<()> = Mutex::new(());

/// `DEBUG_MODE=1|true|yes|on` enables diagnostics that are otherwise pure noise
/// for normal use. Read once per process so it can be flipped without rebuilding.
pub fn debug_enabled() -> bool {
    static DEBUG_ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DEBUG_ENABLED.get_or_init(|| {
        std::env::var_os("DEBUG_MODE")
            .and_then(|value| value.to_str().map(str::to_ascii_lowercase))
            .map(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false)
    })
}

pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_error("panic", info);
        default_hook(info);
    }));
}

pub fn log_error(context: &str, error: impl Display) {
    let message = error.to_string();
    let Some(path) = error_log_path() else {
        let _ = writeln!(
            io::stderr().lock(),
            "Unable to persist Cleaver error log: no local data directory is available ({context}: {message})"
        );
        return;
    };

    if let Err(log_error) = append_line(&path, LogLevel::Error, context, &message) {
        let _ = writeln!(
            io::stderr().lock(),
            "Unable to write Cleaver error log at {}: {log_error} ({context}: {message})",
            path.display()
        );
    }
}

pub fn error_log_path() -> Option<PathBuf> {
    log_file_path(ERROR_LOG_FILE_NAME)
}

pub fn info_log_path() -> Option<PathBuf> {
    log_file_path(INFO_LOG_FILE_NAME)
}

fn log_file_path(file_name: &str) -> Option<PathBuf> {
    dirs::data_dir()
        .or_else(dirs::config_dir)
        .map(|directory| directory.join("cleaver").join(file_name))
}

#[derive(Clone, Copy)]
enum LogLevel {
    Error,
    Info,
}

fn append_line(path: &Path, level: LogLevel, context: &str, message: &str) -> io::Result<()> {
    let _guard = ERROR_LOG_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let level = match level {
        LogLevel::Error => "ERROR",
        LogLevel::Info => "INFO",
    };
    let context = single_line(context);
    let message = single_line(message);
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    writeln!(
        file,
        "{} {level} [{context}]: {message}",
        Utc::now().to_rfc3339()
    )
}

/// Same writer and format as errors, but only recorded when `DEBUG_MODE` is set,
/// and it never falls back to stderr.
pub fn log_info(context: &str, message: impl Display) {
    if !debug_enabled() {
        return;
    }

    let message = message.to_string();
    let Some(path) = info_log_path() else {
        return;
    };

    let _ = append_line(&path, LogLevel::Info, context, &message);
}

fn single_line(value: &str) -> String {
    value.replace('\r', "\\r").replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::{ERROR_LOG_FILE_NAME, LogLevel, append_line};
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    #[test]
    fn appends_timestamped_single_line_errors() {
        let directory = std::env::temp_dir().join(format!("cleaver-error-log-{}", Uuid::new_v4()));
        let path: PathBuf = directory.join(ERROR_LOG_FILE_NAME);

        append_line(
            &path,
            LogLevel::Error,
            "ipc",
            "request failed\nwith details",
        )
        .unwrap();
        append_line(&path, LogLevel::Error, "recorder", "encoder failed").unwrap();

        let contents = fs::read_to_string(&path).unwrap();
        let lines = contents.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains(" ERROR [ipc]: request failed\\nwith details"));
        assert!(lines[1].contains(" ERROR [recorder]: encoder failed"));

        fs::remove_dir_all(directory).unwrap();
    }
}
