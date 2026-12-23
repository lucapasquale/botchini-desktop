//! Structured logging + Loki shipping, mirroring the botchini server's
//! `Botchini.LokiLogger` shape so both apps land in the same stream set:
//!
//! * every log line is also written to stderr as LoggerJSON-shaped JSON
//!   (`{"level":"info","message":"...","service":"botchini-desktop",...}`),
//! * the same lines are buffered and pushed to Loki's push API every 5 s
//!   (or at 100 lines), grouped by `level` stream label, exactly like the
//!   Elixir logger — Loki's `loki.process.remote` then extracts
//!   `severity`/`message` (its `stage.json` expects those field names).
//!
//! Shipping is best-effort and fully off when no endpoint is configured:
//! local runs and tests never touch the network unless
//! `BOTCHINI_LOKI_ENDPOINT` (or `--loki-endpoint`) is set. Cloudflare
//! Access headers come from the same env names the server uses
//! (`OTEL_EXPORTER_OTLP_CLIENT_ID` / `_SECRET`) so one credential pair
//! covers both apps.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const SERVICE: &str = "botchini-desktop";

/// Production defaults. The exe is run by double-click (no console, no env
/// vars set), so observability must be on out of the box; overrides still
/// win via `--loki-endpoint` / `BOTCHINI_LOKI_ENDPOINT`.
pub const DEFAULT_LOKI_ENDPOINT: &str = "https://grafana-alloy.luca.codes";
pub const DEFAULT_PROM_ENDPOINT: &str = "https://prometheus.luca.codes/api/v1/write";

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
            Level::Warn => "warn",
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

struct Entry {
    level: Level,
    ts_ns: u128,
    message: String,
}

pub struct Logger {
    min_level: Level,
    buffer: Mutex<VecDeque<Entry>>,
    endpoint: Option<String>,
    headers: Vec<(String, String)>,
    labels: Vec<(String, String)>,
    /// Append-only log file next to the exe (`botchini-desktop.log`).
    /// This is the user-visible record when launched by double-click,
    /// where stderr have nowhere to go on Windows GUI subsystem launches.
    file: Option<std::path::PathBuf>,
    /// Set once the flusher thread should stop (process exit flush).
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

/// Endpoint resolution: explicit arg > env > production default.
/// The literal `off` (either source) disables shipping.
pub fn resolve_endpoint(explicit: Option<String>, env_key: &str, default: &str) -> Option<String> {
    let chosen = explicit
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var(env_key).ok())
        .unwrap_or_else(|| default.to_string());
    let chosen = chosen.trim().trim_end_matches('/').to_string();
    if chosen.eq_ignore_ascii_case("off") || chosen.is_empty() {
        None
    } else {
        Some(chosen)
    }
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
    /// Configure from CLI/env. Call once at startup. Precedence: explicit
    /// arg > `BOTCHINI_LOKI_ENDPOINT` env > production default above.
    /// `BOTCHINI_LOKI_ENDPOINT=off` (or `--loki-endpoint off`) disables
    /// shipping entirely (stderr + file only) for local runs.
    pub fn init(endpoint: Option<String>) -> Arc<Logger> {
        let endpoint = resolve_endpoint(endpoint, "BOTCHINI_LOKI_ENDPOINT", DEFAULT_LOKI_ENDPOINT);

        let mut headers = Vec::new();
        if let Ok(id) = std::env::var("OTEL_EXPORTER_OTLP_CLIENT_ID") {
            if !id.is_empty() {
                headers.push(("CF-Access-Client-Id".into(), id));
            }
        }
        if let Ok(secret) = std::env::var("OTEL_EXPORTER_OTLP_CLIENT_SECRET") {
            if !secret.is_empty() {
                headers.push(("CF-Access-Client-Secret".into(), secret));
            }
        }

        let host = hostname();
        let mut labels = vec![
            ("service".into(), SERVICE.to_string()),
            ("environment".into(), "production".to_string()),
        ];
        if !host.is_empty() {
            labels.push(("host".into(), host));
        }

        let logger = Arc::new(Logger {
            min_level: Level::from_env(),
            buffer: Mutex::new(VecDeque::new()),
            endpoint,
            headers,
            labels,
            file: default_log_file(),
            stop: Arc::new(AtomicBool::new(false)),
            handle: None,
        });
        let _ = LOGGER.set(logger.clone());

        if logger.endpoint.is_some() {
            let flush_logger = logger.clone();
            let stop = logger.stop.clone();
            let handle = std::thread::spawn(move || {
                let mut last = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(250));
                    let due = last.elapsed() >= Duration::from_secs(5)
                        || flush_logger.buffer.lock().map(|b| b.len() >= 100).unwrap_or(false);
                    if due {
                        flush_logger.flushNow();
                        last = Instant::now();
                    }
                }
                flush_logger.flushNow();
            });
            // Intentionally leaked JoinHandle: flusher is daemon-like;
            // shutdown flips the stop flag and flushes synchronously.
            std::mem::forget(handle);
        }
        logger
    }

    pub fn get() -> Option<Arc<Logger>> {
        LOGGER.get().cloned()
    }

    pub fn log(&self, level: Level, message: impl Into<String>) {
        if level < self.min_level {
            return;
        }
        let message = message.into();
        let ts_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let line = json_line(level, ts_ns, &message, &self.labels);
        // stderr copy, LoggerJSON-shaped (console runs).
        eprintln!("{line}");
        // File copy: the visible record for double-click launches.
        if let Some(path) = &self.file {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let _ = writeln!(f, "{line}");
            }
        }
        if self.endpoint.is_some() {
            if let Ok(mut buf) = self.buffer.lock() {
                buf.push_back(Entry { level, ts_ns, message });
            }
        }
    }

    fn flushNow(&self) {
        let Some(endpoint) = self.endpoint.clone() else { return };
        let entries: Vec<Entry> = {
            let Ok(mut buf) = self.buffer.lock() else { return };
            buf.drain(..).collect()
        };
        if entries.is_empty() {
            return;
        }
        let body = loki_payload(&self.labels, &entries);
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(5)))
                .build(),
        );
        let mut req = agent.post(format!("{endpoint}/loki/api/v1/push"));
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        match req.content_type("application/json").send(body) {
            Ok(_) => {}
            Err(e) => {
                eprintln!(
                    "{}",
                    json_line(
                        Level::Warn,
                        now_ns(),
                        &format!("loki push failed: {e}"),
                        &self.labels
                    )
                );
            }
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.flushNow();
    }
}

fn now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn hostname() -> String {
    // No HOSTNAME dependency: the env on Windows CI/users is unreliable, so
    // fall back to COMPUTERNAME / HOSTNAME env, else empty (label omitted).
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

/// `{"level":"info","message":"...","service":"botchini-desktop","host":"..."}` —
/// the field names Alloy's `loki.process.remote` stage.json extracts.
fn json_line(level: Level, _ts_ns: u128, message: &str, labels: &[(String, String)]) -> String {
    let mut out = String::from("{");
    out.push_str(&format!("\"level\":{}", serde_json::to_string(level.as_str()).unwrap()));
    out.push_str(&format!(",\"message\":{}", serde_json::to_string(message).unwrap()));
    for (k, v) in labels {
        out.push_str(&format!(
            ",{}:{}",
            serde_json::to_string(k).unwrap(),
            serde_json::to_string(v).unwrap()
        ));
    }
    out.push('}');
    out
}

/// Loki push payload, grouped by level stream — same shape as the Elixir
/// `Botchini.LokiLogger.flush_buffer/2`.
fn loki_payload(labels: &[(String, String)], entries: &[Entry]) -> String {
    use std::collections::BTreeMap;
    let mut by_level: BTreeMap<&'static str, Vec<&Entry>> = BTreeMap::new();
    for e in entries {
        by_level.entry(e.level.as_str()).or_default().push(e);
    }
    let mut streams = String::from("[");
    let mut first_stream = true;
    for (level, ents) in by_level {
        if !first_stream {
            streams.push(',');
        }
        first_stream = false;
        streams.push_str("{\"stream\":{");
        let mut first_label = true;
        for (k, v) in labels {
            if !first_label {
                streams.push(',');
            }
            first_label = false;
            streams.push_str(&format!(
                "{}:{}",
                serde_json::to_string(k).unwrap(),
                serde_json::to_string(v).unwrap()
            ));
        }
        if !first_label {
            streams.push(',');
        }
        streams.push_str(&format!(
            "\"level\":{}",
            serde_json::to_string(level).unwrap()
        ));
        streams.push_str("},\"values\":[");
        let mut first = true;
        for e in ents {
            if !first {
                streams.push(',');
            }
            first = false;
            streams.push_str(&format!(
                "[{},{}]",
                serde_json::to_string(&e.ts_ns.to_string()).unwrap(),
                serde_json::to_string(&e.message).unwrap()
            ));
        }
        streams.push_str("]}");
    }
    streams.push(']');
    format!("{{\"streams\":{streams}}}")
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
    fn payload_groups_by_level_and_carries_service_label() {
        let labels = vec![
            ("service".into(), SERVICE.into()),
            ("environment".into(), "production".into()),
        ];
        let entries = vec![
            Entry { level: Level::Info, ts_ns: 1, message: "hi".into() },
            Entry { level: Level::Warn, ts_ns: 2, message: "careful".into() },
        ];
        let body = loki_payload(&labels, &entries);
        assert!(body.contains("\"service\":\"botchini-desktop\""));
        assert!(body.contains("\"level\":\"info\""));
        assert!(body.contains("\"level\":\"warn\""));
        assert!(body.contains("\"hi\""));
    }

    #[test]
    fn json_line_uses_severity_and_message_fields() {
        let labels = vec![("service".into(), SERVICE.into())];
        let line = json_line(Level::Info, 0, "hello", &labels);
        assert!(line.contains("\"level\":\"info\""));
        assert!(line.contains("\"message\":\"hello\""));
    }
}
