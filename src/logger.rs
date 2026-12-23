use std::sync::{Arc, OnceLock};

use crate::telemetry;

pub const SERVICE: &str = "botchini-desktop";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl Level {
    pub fn as_str(&self) -> &'static str {
        match self {
            Level::Debug => "debug",
            Level::Info => "info",
            Level::Warn => "warning",
            Level::Error => "error",
        }
    }
    fn from_env() -> Level {
        match std::env::var("BD_LOG_LEVEL").as_deref() {
            Ok("debug") | Ok("trace") => Level::Debug,
            Ok("warn") | Ok("warning") => Level::Warn,
            Ok("error") => Level::Error,
            _ => Level::Info,
        }
    }
}

pub struct Logger {
    min_level: Level,
    file: Option<std::path::PathBuf>,
}

/// Log file candidates, in order: next to the exe (the visible record the
/// user expects), else the OS temp dir (always writable). The first path
/// that opens for append wins; `None` if none do.
pub fn log_file_candidates() -> Vec<std::path::PathBuf> {
    let mut v = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            v.push(dir.join("botchini-desktop.log"));
        }
    }
    v.push(std::env::temp_dir().join("botchini-desktop.log"));
    v.push(std::path::PathBuf::from("botchini-desktop.log"));
    v
}

/// Picks the first writable candidate (probes by opening for append).
pub fn default_log_file() -> Option<std::path::PathBuf> {
    use std::io::Write;
    for path in log_file_candidates() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = f.write_all(b"");
            return Some(path);
        }
    }
    None
}

static LOGGER: OnceLock<Arc<Logger>> = OnceLock::new();

impl Logger {
    pub fn init() {
        let _ = LOGGER.set(Arc::new(Logger { min_level: Level::from_env(), file: default_log_file() }));
    }

    pub fn get() -> Option<Arc<Logger>> {
        LOGGER.get().cloned()
    }

    pub fn log(&self, level: Level, message: impl Into<String>) {
        if level < self.min_level {
            return;
        }
        let message = message.into();
        let line = json_line(level, &message);
        eprintln!("{line}");
        if let Some(path) = &self.file {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
        telemetry::log(level.as_str(), &message);
    }
}

fn json_line(level: Level, message: &str) -> String {
    serde_json::json!({ "level": level.as_str(), "message": message, "service": SERVICE }).to_string()
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if let Some(l) = $crate::logger::Logger::get() {
            l.log($crate::logger::Level::Info, format!($($arg)*));
        } else {
            eprintln!($($arg)*);
        }
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if let Some(l) = $crate::logger::Logger::get() {
            l.log($crate::logger::Level::Warn, format!($($arg)*));
        } else {
            eprintln!($($arg)*);
        }
    };
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if let Some(l) = $crate::logger::Logger::get() {
            l.log($crate::logger::Level::Error, format!($($arg)*));
        } else {
            eprintln!($($arg)*);
        }
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if let Some(l) = $crate::logger::Logger::get() {
            l.log($crate::logger::Level::Debug, format!($($arg)*));
        } else if std::env::var("BD_TRACE").is_ok() {
            eprintln!($($arg)*);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_line_has_the_level_and_message() {
        let line: serde_json::Value = serde_json::from_str(&json_line(Level::Warn, "say \"hi\"")).unwrap();
        assert_eq!(line["level"], "warning");
        assert_eq!(line["message"], "say \"hi\"");
    }
}
