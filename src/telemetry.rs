use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::session::Session;

const INTERVAL: Duration = Duration::from_secs(15);
const TIMEOUT: Duration = Duration::from_secs(5);
const MIN_WINDOW: Duration = Duration::from_secs(1);
const MAX_LOGS: usize = 100;
const MAX_BUFFERED: usize = 500;

static TELEMETRY: OnceLock<Telemetry> = OnceLock::new();

struct Line {
    at: Instant,
    level: &'static str,
    message: String,
}

#[derive(Clone, Copy)]
struct Counters {
    at: Instant,
    frames: u64,
    bytes: u64,
    keyframe_requests: u64,
    frames_skipped: u64,
}

struct Current {
    session: Arc<Session>,
    last: Option<Counters>,
}

struct Telemetry {
    url: String,
    key: Mutex<Option<String>>,
    logs: Mutex<VecDeque<Line>>,
    current: Mutex<Option<Current>>,
    sending: Mutex<()>,
}

pub fn init(url: Option<String>) {
    let Some(url) = url else { return };
    if TELEMETRY.set(Telemetry::new(url)).is_ok() {
        std::thread::spawn(|| loop {
            std::thread::sleep(INTERVAL);
            flush();
        });
    }
}

pub fn endpoint(explicit: Option<&str>, whip_url: &str) -> Option<String> {
    match explicit {
        Some("off") => None,
        Some(url) => Some(url.to_owned()),
        None => {
            let base = whip_url.trim_end_matches('/').strip_suffix("/api/whip")?;
            Some(format!("{base}/api/desktop/telemetry"))
        }
    }
}

pub fn set_key(key: Option<&str>) {
    if let Some(telemetry) = TELEMETRY.get() {
        *telemetry.key.lock().unwrap() = key.map(str::to_owned);
    }
}

pub fn log(level: &'static str, message: &str) {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.log(level, message);
    }
}

pub fn start_session(session: Arc<Session>) {
    if let Some(telemetry) = TELEMETRY.get() {
        *telemetry.current.lock().unwrap() = Some(Current { session, last: None });
    }
}

pub fn end_session() {
    flush();
    if let Some(telemetry) = TELEMETRY.get() {
        *telemetry.current.lock().unwrap() = None;
    }
}

pub fn flush() {
    if let Some(telemetry) = TELEMETRY.get() {
        telemetry.flush();
    }
}

impl Telemetry {
    fn new(url: String) -> Self {
        Self {
            url,
            key: Mutex::default(),
            logs: Mutex::default(),
            current: Mutex::default(),
            sending: Mutex::default(),
        }
    }

    fn log(&self, level: &'static str, message: &str) {
        let mut logs = self.logs.lock().unwrap();
        if logs.len() == MAX_BUFFERED {
            logs.pop_front();
        }
        logs.push_back(Line { at: Instant::now(), level, message: message.to_owned() });
    }

    fn flush(&self) {
        let _sending = self.sending.lock().unwrap();
        let Some(key) = self.key.lock().unwrap().clone() else { return };
        let video = self.current.lock().unwrap().as_mut().and_then(|current| current.measure(Instant::now()));
        let lines: Vec<Line> = {
            let mut logs = self.logs.lock().unwrap();
            let count = logs.len().min(MAX_LOGS);
            logs.drain(..count).collect()
        };
        if video.is_none() && lines.is_empty() {
            return;
        }

        match self.send(&key, &body(video, &lines)) {
            Ok(()) => {}
            Err(e) => {
                if matches!(e, ureq::Error::StatusCode(401)) {
                    let mut current = self.key.lock().unwrap();
                    if current.as_ref() == Some(&key) {
                        *current = None;
                    }
                }
                let mut logs = self.logs.lock().unwrap();
                let room = MAX_BUFFERED - logs.len();
                let skipped = lines.len().saturating_sub(room);
                for line in lines.into_iter().skip(skipped).rev() {
                    logs.push_front(line);
                }
            }
        }
    }

    fn send(&self, key: &str, body: &Value) -> Result<(), ureq::Error> {
        let agent =
            ureq::Agent::new_with_config(ureq::Agent::config_builder().timeout_global(Some(TIMEOUT)).build());
        agent
            .post(&self.url)
            .header("Authorization", format!("Bearer {key}"))
            .content_type("application/json")
            .send(body.to_string())
            .map(drop)
    }
}

impl Current {
    fn measure(&mut self, now: Instant) -> Option<Value> {
        let stats = &self.session.stats;
        if !stats.connected.load(Ordering::Relaxed) {
            return None;
        }
        let counters = Counters {
            at: now,
            frames: stats.video_frames.load(Ordering::Relaxed),
            bytes: stats.video_bytes.load(Ordering::Relaxed),
            keyframe_requests: stats.keyframe_requests.load(Ordering::Relaxed),
            frames_skipped: stats.frames_skipped.load(Ordering::Relaxed),
        };
        let Some(last) = self.last else {
            self.last = Some(counters);
            return None;
        };
        let elapsed = now - last.at;
        if elapsed < MIN_WINDOW {
            return None;
        }
        self.last = Some(counters);
        let seconds = elapsed.as_secs_f64();
        Some(json!({
            "fps": (counters.frames - last.frames) as f64 / seconds,
            "kbps": (counters.bytes - last.bytes) as f64 * 8.0 / 1000.0 / seconds,
            "height": stats.height.load(Ordering::Relaxed),
            "keyframe_requests": counters.keyframe_requests - last.keyframe_requests,
            "target_kbps": stats.target_kbps.load(Ordering::Relaxed),
            "frames_skipped": counters.frames_skipped - last.frames_skipped,
            "packet_loss_percent": stats.max_loss_permille.swap(0, Ordering::Relaxed) as f64 / 10.0,
            "rtt_ms": stats.rtt_ms.load(Ordering::Relaxed),
            "queue_ms": stats.max_queued_ms.swap(0, Ordering::Relaxed),
        }))
    }
}

fn body(video: Option<Value>, lines: &[Line]) -> Value {
    let logs: Vec<Value> = lines
        .iter()
        .map(|line| {
            json!({
                "level": line.level,
                "message": line.message,
                "age_ms": line.at.elapsed().as_millis() as u64,
            })
        })
        .collect();
    json!({ "version": env!("CARGO_PKG_VERSION"), "video": video, "logs": logs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    fn serve_once(status: &'static str) -> (String, JoinHandle<String>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/desktop/telemetry", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
                let text = String::from_utf8_lossy(&request).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ")?.parse::<usize>().ok())
                        .unwrap();
                    if body.len() >= length {
                        write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                        return text;
                    }
                }
            }
        });
        (url, thread)
    }

    fn telemetry(url: String) -> Telemetry {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let telemetry = Telemetry::new(url);
        *telemetry.key.lock().unwrap() = Some("secret".into());
        telemetry.log("warning", "no audio");
        telemetry
    }

    #[test]
    fn derives_the_endpoint_from_the_server() {
        let whip = "https://example.com/api/whip/";
        assert_eq!(endpoint(None, whip).unwrap(), "https://example.com/api/desktop/telemetry");
        assert_eq!(endpoint(Some("http://x/t"), whip).unwrap(), "http://x/t");
        assert_eq!(endpoint(Some("off"), whip), None);
        assert_eq!(endpoint(None, "https://example.com/whip"), None);
    }

    #[test]
    fn sends_the_logs_with_the_key() {
        let (url, server) = serve_once("204 No Content");
        let telemetry = telemetry(url);
        telemetry.flush();
        let request = server.join().unwrap();
        assert!(request.contains("Bearer secret"));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(body["logs"][0]["level"], "warning");
        assert_eq!(body["logs"][0]["message"], "no audio");
        assert!(telemetry.logs.lock().unwrap().is_empty());
    }

    #[test]
    fn keeps_the_logs_when_the_server_fails() {
        let (url, server) = serve_once("503 Service Unavailable");
        let telemetry = telemetry(url);
        telemetry.flush();
        server.join().unwrap();
        assert_eq!(telemetry.logs.lock().unwrap().len(), 1);
        assert!(telemetry.key.lock().unwrap().is_some());
    }

    #[test]
    fn waits_for_a_new_login_when_the_key_is_refused() {
        let (url, server) = serve_once("401 Unauthorized");
        let telemetry = telemetry(url);
        telemetry.flush();
        server.join().unwrap();
        assert_eq!(telemetry.logs.lock().unwrap().len(), 1);
        assert!(telemetry.key.lock().unwrap().is_none());
        telemetry.flush();
    }

    #[test]
    fn drops_the_oldest_logs() {
        let telemetry = telemetry("http://127.0.0.1:1".into());
        for i in 0..MAX_BUFFERED {
            telemetry.log("info", &i.to_string());
        }
        let logs = telemetry.logs.lock().unwrap();
        assert_eq!(logs.len(), MAX_BUFFERED);
        assert_eq!(logs[0].message, "0");
    }

    #[test]
    fn measures_what_was_sent_since_the_last_report() {
        let session = Arc::new(Session::default());
        let mut current = Current { session: session.clone(), last: None };
        let start = Instant::now();
        assert!(current.measure(start).is_none());

        session.stats.connected.store(true, Ordering::Relaxed);
        session.stats.video_frames.store(10, Ordering::Relaxed);
        assert!(current.measure(start).is_none());

        session.stats.video_frames.store(310, Ordering::Relaxed);
        session.stats.video_bytes.store(5_000_000, Ordering::Relaxed);
        session.stats.keyframe_requests.store(2, Ordering::Relaxed);
        session.stats.height.store(1080, Ordering::Relaxed);
        session.stats.target_kbps.store(6000, Ordering::Relaxed);
        session.stats.frames_skipped.store(7, Ordering::Relaxed);
        session.stats.max_loss_permille.store(125, Ordering::Relaxed);
        session.stats.rtt_ms.store(40, Ordering::Relaxed);
        session.stats.max_queued_ms.store(300, Ordering::Relaxed);
        assert_eq!(
            current.measure(start + Duration::from_secs(10)).unwrap(),
            json!({
                "fps": 30.0,
                "kbps": 4000.0,
                "height": 1080,
                "keyframe_requests": 2,
                "target_kbps": 6000,
                "frames_skipped": 7,
                "packet_loss_percent": 12.5,
                "rtt_ms": 40,
                "queue_ms": 300,
            })
        );
    }
}
