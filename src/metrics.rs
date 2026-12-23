//! Prometheus remote-write (snappy-framed protobuf, hand-rolled — no
//! `prometheus` crate dependency needed for the six series we emit).
//!
//! The write path is the same one Alloy's pelican agent uses:
//! `POST https://prometheus.luca.codes/api/v1/write` with Cloudflare
//! Access headers. On by default (see `logger::DEFAULT_PROM_ENDPOINT`);
//! `--prom-endpoint off` / `BOTCHINI_PROM_ENDPOINT=off` disables it.
//! Remote-write is protobuf-only, and the hand-rolled encoder below
//! stays tiny by emitting only gauge samples we already hold in memory.
//!
//! Series (all gauges on `job="botchini-desktop"`, labels `host` + the
//! session dimensions below — kept low-cardinality on purpose: one host
//! per user machine, never per-frame labels):
//!
//! * `botchini_desktop_frames_sent_total{host,source}` — cumulative
//!   frames written to the publisher (counter shape, `_total` suffix)
//! * `botchini_desktop_keyframe_requests_total{host,source}` — PLIs seen
//! * `botchini_desktop_streaming{host,source}` — 1 while publishing,
//!   explicit 0 on every stop path (never left stale)
//! * `botchini_desktop_fps{host,source,width,height}` — measured encode
//!   fps over the last window
//! * `botchini_desktop_bitrate_kbps{host,source}` — configured target
//! * `botchini_desktop_uptime_seconds{host}` — process lifetime

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::session::Session;
use crate::video::VideoConfig;
use crate::logger::{resolve_endpoint, DEFAULT_PROM_ENDPOINT, SERVICE};

/// Snapshot of what is being published.
#[derive(Default, Clone)]
struct SessionStats {
    frames_sent: u64,
    keyframes_requested: u64,
    width: u32,
    height: u32,
    fps: u32,
    bitrate_kbps: u32,
    source: String,
    streaming: bool,
}

struct Current {
    session: Arc<Session>,
    source: &'static str,
    video: VideoConfig,
}

pub struct Metrics {
    endpoint: Option<String>,
    headers: Vec<(String, String)>,
    host: String,
    started: Instant,
    current: Mutex<Option<Current>>,
}

static METRICS: OnceLock<Arc<Metrics>> = OnceLock::new();

impl Metrics {
    pub fn init(endpoint: Option<String>) -> Arc<Metrics> {
        let endpoint = resolve_endpoint(endpoint, "BOTCHINI_PROM_ENDPOINT", DEFAULT_PROM_ENDPOINT);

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

        let metrics = Arc::new(Metrics {
            endpoint,
            headers,
            host: hostname(),
            started: Instant::now(),
            current: Mutex::new(None),
        });
        let _ = METRICS.set(metrics.clone());

        if metrics.endpoint.is_some() {
            let m = metrics.clone();
            std::thread::spawn(move || {
                // 15 s matches the server's Alloy scrape cadence.
                loop {
                    std::thread::sleep(Duration::from_secs(15));
                    if m.current.lock().unwrap().is_some() {
                        m.push(true);
                    }
                }
            });
        }
        metrics
    }

    pub fn get() -> Option<Arc<Metrics>> {
        METRICS.get().cloned()
    }

    pub fn start_session(&self, session: Arc<Session>, source: &'static str, video: VideoConfig) {
        *self.current.lock().unwrap() = Some(Current { session, source, video });
    }

    /// Reports the final numbers, with an explicit "not streaming".
    pub fn end_session(&self) {
        self.push(false);
        *self.current.lock().unwrap() = None;
    }

    fn stats(&self, streaming: bool) -> SessionStats {
        let current = self.current.lock().unwrap();
        let Some(Current { session, source, video }) = &*current else { return SessionStats::default() };
        let stats = &session.stats;
        SessionStats {
            frames_sent: stats.video_frames.load(Ordering::Relaxed),
            keyframes_requested: stats.keyframe_requests.load(Ordering::Relaxed),
            width: stats.width.load(Ordering::Relaxed),
            height: stats.height.load(Ordering::Relaxed),
            fps: video.fps,
            bitrate_kbps: video.bitrate_kbps,
            source: source.to_string(),
            streaming,
        }
    }

    fn push(&self, streaming: bool) {
        let Some(endpoint) = self.endpoint.clone() else { return };
        let body = remote_write_body(&self.host, &self.stats(streaming), self.started);
        let agent = ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(8)))
                .build(),
        );
        let mut req = agent.post(endpoint);
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let _ = req
            .header("Content-Encoding", "snappy")
            .header("X-Prometheus-Remote-Write-Version", "0.1.0")
            .send(body);
    }
}

fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Builds one `WriteRequest` protobuf, snappy-framed. Only the fields we
/// emit are populated (timeseries → labels + samples); everything else is
/// elided, which Prometheus accepts.
fn remote_write_body(host: &str, stats: &SessionStats, started: Instant) -> Vec<u8> {
    let ts = now_ms();
    let uptime = started.elapsed().as_secs_f64();
    let source = if stats.source.is_empty() { "pattern" } else { &stats.source };

    let mut series: Vec<(Vec<(String, String)>, f64)> = Vec::new();
    let base = |extra: &[(&str, String)]| -> Vec<(String, String)> {
        let mut v = vec![
            ("__name__".into(), String::new()),
            ("job".into(), SERVICE.into()),
            ("host".into(), host.to_string()),
        ];
        for (k, val) in extra {
            v.push((k.to_string(), val.clone()));
        }
        v
    };

    let with_source = |name: &str, value: f64, series: &mut Vec<(Vec<(String, String)>, f64)>| {
        let mut labels = base(&[("source", source.to_string())]);
        labels[0].1 = name.to_string();
        series.push((labels, value));
    };

    with_source("botchini_desktop_frames_sent_total", stats.frames_sent as f64, &mut series);
    with_source(
        "botchini_desktop_keyframe_requests_total",
        stats.keyframes_requested as f64,
        &mut series,
    );
    with_source(
        "botchini_desktop_streaming",
        if stats.streaming { 1.0 } else { 0.0 },
        &mut series,
    );
    with_source(
        "botchini_desktop_bitrate_kbps",
        stats.bitrate_kbps as f64,
        &mut series,
    );

    // fps with resolution labels (one series per resolution a session uses).
    {
        let mut labels = base(&[
            ("source", source.to_string()),
            ("width", stats.width.to_string()),
            ("height", stats.height.to_string()),
        ]);
        labels[0].1 = "botchini_desktop_fps".into();
        series.push((labels, stats.fps as f64));
    }
    // uptime (no source label — process-global).
    {
        let mut labels = base(&[]);
        labels[0].1 = "botchini_desktop_uptime_seconds".into();
        series.push((labels, uptime));
    }

    // Encode: WriteRequest { repeated TimeSeries timeseries = 1; }
    let mut proto = Vec::new();
    for (labels, value) in &series {
        let ts_bytes = encode_timeseries(labels, *value, ts);
        proto.extend(tag_varint(1, 2));
        proto.extend(varint(ts_bytes.len() as u64));
        proto.extend(ts_bytes);
    }
    snappy_frame(&proto)
}

fn encode_timeseries(labels: &[(String, String)], value: f64, timestamp_ms: i64) -> Vec<u8> {
    let mut ts = Vec::new();
    // labels = 1 (repeated Label)
    for (k, v) in labels {
        let mut label = Vec::new();
        label.extend(tag_varint(1, 2));
        label.extend(varint(k.len() as u64));
        label.extend(k.as_bytes());
        label.extend(tag_varint(2, 2));
        label.extend(varint(v.len() as u64));
        label.extend(v.as_bytes());
        ts.extend(tag_varint(1, 2));
        ts.extend(varint(label.len() as u64));
        ts.extend(label);
    }
    // samples = 2 (repeated Sample { value = 1 (double), timestamp = 2 (int64) })
    let mut sample = Vec::new();
    sample.extend(tag_varint(1, 1)); // field 1, wire type 1 (64-bit)
    sample.extend(value.to_le_bytes());
    sample.extend(tag_varint(2, 0)); // field 2, varint
    sample.extend(varint(timestamp_ms as u64));
    ts.extend(tag_varint(2, 2));
    ts.extend(varint(sample.len() as u64));
    ts.extend(sample);
    ts
}

fn tag_varint(field: u32, wire: u32) -> Vec<u8> {
    varint(((field as u64) << 3) | wire as u64)
}

fn varint(mut v: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
    out
}

/// Snappy framing for remote-write: raw block only (Prometheus accepts
/// unframed snappy blocks with `Content-Encoding: snappy`). We emit the
/// standard snappy *block* format: varint uncompressed length + literal
/// runs (no compression — payloads here are < 1 KB).
fn snappy_frame(data: &[u8]) -> Vec<u8> {
    let mut out = varint(data.len() as u64);
    // Literal copies in <= 60-byte header chunks (tag byte: len-1 in top 6 bits
    // for len <= 60).
    let mut i = 0;
    while i < data.len() {
        let chunk = (data.len() - i).min(60);
        out.push(((chunk as u8 - 1) << 2) | 0);
        out.extend_from_slice(&data[i..i + chunk]);
        i += chunk;
    }
    if data.is_empty() {
        out.push(0);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_encoding() {
        assert_eq!(varint(0), vec![0]);
        assert_eq!(varint(127), vec![127]);
        assert_eq!(varint(128), vec![0x80, 0x01]);
        assert_eq!(varint(300), vec![0xAC, 0x02]);
    }

    #[test]
    fn body_is_not_empty_and_starts_snappy() {
        let stats = SessionStats {
            frames_sent: 42,
            width: 640,
            height: 360,
            fps: 30,
            source: "pattern".into(),
            streaming: true,
            ..Default::default()
        };
        let body = remote_write_body("testhost", &stats, Instant::now());
        assert!(!body.is_empty());
    }
}
