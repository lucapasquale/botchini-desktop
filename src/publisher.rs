//! The WebRTC publisher loop (str0m, sans-IO).
//!
//! One thread owns the connection and reacts to a single channel: encoded video and audio,
//! incoming datagrams, and the end of the source. It ends the WHIP session with `DELETE`
//! on the way out.

use std::error::Error;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};

use crate::bitrate::{self, Controller, Sample};
use crate::whip;
use crate::BoxErr;

/// Everything the publish loop reacts to, from the capture, encoder and network threads.
pub enum Msg {
    /// Annex-B access unit, its time since the session epoch, and when it was queued.
    Video { data: Vec<u8>, pts: Duration, key: bool, queued: Instant },
    /// Opus packet, and its position in 48 kHz samples since the session epoch.
    Audio { data: Vec<u8>, position: u64 },
    /// Resolution of the stream, known once the first picture arrives.
    VideoSize(u32, u32),
    OnGpu(bool),
    Datagram(Vec<u8>, SocketAddr),
    /// The shared window or screen is gone.
    SourceEnded,
    /// The video can't go on.
    Failed(String),
}

/// How long the server gets to complete ICE and DTLS.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a lost connection gets to come back.
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const RETRY_FOR: Duration = Duration::from_secs(120);
const RETRY_EVERY: Duration = Duration::from_secs(2);

const MAX_QUEUED: Duration = Duration::from_millis(500);
const REPORT_EVERY: Duration = Duration::from_secs(10);

#[derive(Default)]
struct Gate {
    open: bool,
    skipped: u32,
}

enum Verdict {
    Send { skipped: u32 },
    Skip { ask_keyframe: bool },
}

impl Gate {
    fn check(&mut self, key: bool, waited: Duration) -> Verdict {
        if waited > MAX_QUEUED {
            let ask_keyframe = self.open || key;
            self.open = false;
            self.skipped += 1;
            return Verdict::Skip { ask_keyframe };
        }
        if !self.open && !key {
            self.skipped += u32::from(self.skipped > 0);
            return Verdict::Skip { ask_keyframe: false };
        }
        self.open = true;
        Verdict::Send { skipped: std::mem::take(&mut self.skipped) }
    }
}

enum Failure {
    ServerClosed,
    Lost(String),
    Fatal(BoxErr),
}

impl<E: Into<BoxErr>> From<E> for Failure {
    fn from(e: E) -> Self {
        Failure::Fatal(e.into())
    }
}

pub struct Publisher {
    pub whip_url: String,
    pub stream_key: String,
    pub app: Option<String>,
    pub stun: Vec<String>,
    /// Zero of every media timestamp.
    pub epoch: Instant,
    /// Flipped to make the encoder start over from a keyframe.
    pub keyframe: Arc<AtomicBool>,
    pub bitrate: Arc<bitrate::Shared>,
}

/// Live counters of a running session.
#[derive(Default)]
pub struct Stats {
    pub connected: AtomicBool,
    pub video_frames: AtomicU64,
    pub video_bytes: AtomicU64,
    pub audio_packets: AtomicU64,
    pub keyframe_requests: AtomicU64,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub on_gpu: AtomicBool,
    pub target_kbps: AtomicU32,
    pub frames_skipped: AtomicU64,
    pub rtt_ms: AtomicU32,
    pub max_loss_permille: AtomicU32,
    pub max_queued_ms: AtomicU32,
}

impl Publisher {
    /// Publishes until the source ends, the deadline passes, or `stop` flips, and ends the
    /// WHIP session on the way out. Returns why it stopped.
    pub fn run(
        &self,
        messages: Receiver<Msg>,
        sender: Sender<Msg>,
        stats: &Stats,
        stop: &Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<&'static str, BoxErr> {
        let mut resource = None;
        let mut closed_at: Option<Instant> = None;
        let result = loop {
            let attempt = self.connect(&messages, &sender, stats, stop, deadline, &mut resource);
            let was_live = stats.connected.swap(false, Ordering::Relaxed);
            if was_live {
                closed_at = None;
            }
            let reason = match attempt {
                Ok(reason) => break Ok(reason),
                Err(Failure::Fatal(e)) => break Err(e),
                Err(Failure::Lost(reason)) => reason,
                Err(Failure::ServerClosed) => {
                    closed_at = Some(Instant::now());
                    "the server closed the connection".to_string()
                }
            };
            if closed_at.is_none_or(|at| at.elapsed() > RETRY_FOR) {
                break Err(reason.into());
            }
            crate::log_warn!("{reason}, reconnecting");
            if let Some(ended) = wait(&messages, stop, deadline, RETRY_EVERY) {
                break ended;
            }
        };

        if let Some(url) = resource {
            match whip::delete_session(&url, &self.stream_key) {
                Ok(()) => crate::log_info!("WHIP session ended"),
                Err(e) => crate::log_warn!("{e} (the server will close the idle room)"),
            }
        }
        result
    }

    fn connect(
        &self,
        messages: &Receiver<Msg>,
        sender: &Sender<Msg>,
        stats: &Stats,
        stop: &Arc<AtomicBool>,
        deadline: Option<Instant>,
        resource: &mut Option<String>,
    ) -> Result<&'static str, Failure> {
        // ICE gathering happens in the offer: bind first, add host+srflx
        // candidates, then negotiate. No trickle (server answers PATCH 405).
        // Bind to the loopback interface when the WHIP host is local,
        // otherwise to all interfaces (the host candidate then carries the
        // real outbound address, which ICE requires).
        let bind_addr = if self.whip_url.contains("127.0.0.1")
            || self.whip_url.contains("localhost")
        {
            "127.0.0.1:0"
        } else {
            "0.0.0.0:0"
        };
        let socket = UdpSocket::bind(bind_addr)?;
        let local = socket.local_addr()?;

        // DTLS identity: ECDSA P-256 self-signed cert via rcgen/ring.
        // (The rust-crypto provider in dimpl only loads ECDSA keys; the
        // server side now also accepts ECDHE-ECDSA suites — see the
        // ex_dtls cipher-list patch. Client cert required by the server.)
        let dtls_cert = {
            use rcgen::{CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256};
            let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
                .map_err(|e| format!("dtls keygen: {e}"))?;
            let mut params = CertificateParams::new(Vec::<String>::new())
                .map_err(|e| format!("dtls cert params: {e}"))?;
            let mut dn = DistinguishedName::new();
            dn.push(DnType::OrganizationName, "Botchini".to_string());
            dn.push(DnType::CommonName, "Botchini Desktop".to_string());
            params.distinguished_name = dn;
            params.is_ca = IsCa::NoCa;
            let cert = params.self_signed(&key_pair).map_err(|e| format!("dtls self-sign: {e}"))?;
            dimpl::DtlsCertificate {
                certificate: cert.der().to_vec(),
                private_key: key_pair.serialize_der(),
            }
        };

        let mut rtc = RtcConfig::new()
            .set_dtls_cert(dtls_cert)
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .set_stats_interval(Some(bitrate::TICK))
            .build(Instant::now());

        // The address we declare to str0m as the local destination of
        // every inbound datagram. It MUST equal a local Host candidate's
        // address: the ICE agent (crate `is`) discards binding requests
        // whose destination matches no local candidate, so feeding it
        // the wildcard bind (0.0.0.0:port) makes it silently drop every
        // remote connectivity check — no binding response ever goes
        // out, no pair validates on the peer, and the peer's DTLS
        // transport holds its ServerHello forever. Declare the real
        // outbound interface address instead (same substitution the
        // host candidate already uses below).
        let local_dest = if local.ip().is_unspecified() {
            match outbound_addr() {
                Some(ip) => std::net::SocketAddr::new(ip, local.port()),
                None => local,
            }
        } else {
            local
        };

        // An unspecified bind (0.0.0.0) is not a usable candidate address:
        // str0m rejects it. Substitute the outbound interface address.
        let host_addr = local_dest;
        let host = Candidate::host(host_addr, "udp").map_err(|e| format!("host candidate: {e}"))?;
        let _ = rtc.add_local_candidate(host);

        for stun in &self.stun {
            match srflx_candidate(&socket, stun) {
                Ok(Some(c)) => {
                    let _ = rtc.add_local_candidate(c);
                }
                Ok(None) => crate::log_warn!("no srflx candidate via {stun}"),
                Err(e) => crate::log_warn!("STUN {stun} failed: {e}"),
            }
        }

        let mut changes = rtc.sdp_api();
        // One stream keeps both in sync, but each track needs its own id
        let mut add = |kind, track: &str| {
            let stream = Some("botchini-desktop".to_string());
            changes.add_media(kind, Direction::SendOnly, stream, Some(track.to_string()), None)
        };
        let audio_mid = add(MediaKind::Audio, "audio");
        let video_mid = add(MediaKind::Video, "video");

        let (offer, pending) = changes
            .apply()
            .ok_or_else(|| "str0m produced no offer".to_string())?;
        let offer_sdp = offer.to_sdp_string();
        let offer_sdp = offer_sdp.replace("a=setup:actpass", "a=setup:active");
        if std::env::var("BD_TRACE").is_ok() {
            eprintln!("[trace] offer setup rewritten to active");
        }

        let session = whip::post_offer(&self.whip_url, &self.stream_key, self.app.as_deref(), &offer_sdp).map_err(|e| {
            let reason = e.to_string();
            if reason == whip::KEY_REFUSED { Failure::Fatal(e) } else { Failure::Lost(reason) }
        })?;
        crate::log_info!("WHIP session live: {}", session.resource_url);
        *resource = Some(session.resource_url);

        // SDP role fix (offer side, above): with our offer forced to
        // `a=setup:active`, ex_webrtc answers `a=setup:passive` (DTLS
        // server) and str0m inverts that to active (DTLS client) — the
        // complementary pair instead of two clients. The answer is used
        // verbatim; no rewriting here.
        let answer = SdpAnswer::from_sdp_string(&session.answer_sdp)
            .map_err(|e| format!("parsing WHIP answer SDP: {e}"))?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| format!("accepting WHIP answer: {e}"))?;
        let mids = (video_mid, audio_mid);
        self.publish(rtc, socket, local_dest, mids, messages, sender.clone(), stats, stop, deadline)
    }

    #[allow(clippy::too_many_arguments)]
    fn publish(
        &self,
        mut rtc: Rtc,
        socket: UdpSocket,
        local_dest: SocketAddr,
        (video_mid, audio_mid): (Mid, Mid),
        messages: &Receiver<Msg>,
        sender: Sender<Msg>,
        stats: &Stats,
        stop: &Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<&'static str, Failure> {
        let mut params = |mid, codec| {
            let writer = rtc.writer(mid)?;
            // Fragmenting keyframes over packets takes packetization mode 1, and openh264
            // encodes baseline
            let found = writer.payload_params().filter(|p| p.spec().codec == codec).max_by_key(|p| {
                let format = p.spec().format;
                (format.packetization_mode == Some(1), format.profile_level_id == Some(0x42e01f))
            });
            found.map(|p| (p.pt(), p.spec().clock_rate))
        };
        let (video_pt, video_freq) =
            params(video_mid, Codec::H264).ok_or("server did not negotiate H.264")?;
        let audio = params(audio_mid, Codec::Opus);
        if audio.is_none() {
            crate::log_warn!("server did not negotiate Opus, publishing without audio");
        }

        let closing = Arc::new(AtomicBool::new(false));
        let receiver = spawn_receiver(socket.try_clone()?, sender, closing.clone())?;
        let _guard = scopeguard(|| {
            closing.store(true, Ordering::Relaxed);
            let _ = receiver.join();
        });

        let trace = std::env::var("BD_TRACE").is_ok();
        // Video only makes sense to the server from a keyframe on
        let mut gate = Gate::default();
        let mut unreported = 0;
        let mut reported_at: Option<Instant> = None;
        let mut controller: Option<Controller> = None;
        let mut sample = Sample::default();
        let mut sampled = (Instant::now(), stats.video_bytes.load(Ordering::Relaxed));
        let mut lost_at = Some((Instant::now(), CONNECT_TIMEOUT));

        loop {
            // str0m has to be drained after every input, until it only has a timeout left
            let timeout = loop {
                match rtc.poll_output().map_err(|e| format!("str0m poll: {e}"))? {
                    Output::Timeout(at) => break at,
                    Output::Transmit(t) => {
                        if trace {
                            eprintln!("[tx] {} bytes -> {} {}", t.contents.len(), t.destination, stun_summary(&t.contents));
                        }
                        // An IPv6 destination can't be reached from a v4 socket, and the v4
                        // pair carries the session anyway
                        let _ = socket.send_to(&t.contents, t.destination);
                    }
                    Output::Event(Event::Connected) => {
                        crate::log_info!("connected to the server");
                        stats.connected.store(true, Ordering::Relaxed);
                        self.keyframe.store(true, Ordering::Relaxed);
                        lost_at = None;
                    }
                    Output::Event(Event::IceConnectionStateChange(state)) => {
                        crate::log_info!("ICE {state:?}");
                        if state == IceConnectionState::Disconnected {
                            lost_at = Some((Instant::now(), RECONNECT_TIMEOUT));
                        } else if stats.connected.load(Ordering::Relaxed) {
                            lost_at = None;
                        }
                    }
                    Output::Event(Event::Closed) => {
                        return Err(Failure::ServerClosed);
                    }
                    Output::Event(Event::KeyframeRequest(_)) => {
                        self.keyframe.store(true, Ordering::Relaxed);
                        stats.keyframe_requests.fetch_add(1, Ordering::Relaxed);
                    }
                    Output::Event(Event::PeerStats(peer)) => {
                        sample.loss = peer.egress_loss_fraction.unwrap_or(0.0);
                        stats.max_loss_permille.fetch_max((sample.loss * 1000.0) as u32, Ordering::Relaxed);
                        if let Some(rtt) = peer.rtt {
                            stats.rtt_ms.store(rtt.as_millis() as u32, Ordering::Relaxed);
                        }
                    }
                    Output::Event(_) => {}
                }
            };

            if stop.load(Ordering::Relaxed) {
                return Ok("stopped");
            }
            let now = Instant::now();
            if deadline.is_some_and(|at| now >= at) {
                return Ok("duration reached");
            }
            if lost_at.is_some_and(|(since, limit)| now - since > limit) {
                return Err(Failure::Lost(if stats.connected.load(Ordering::Relaxed) {
                    "connection to the server was lost".into()
                } else {
                    "could not connect to the server (UDP blocked?)".into()
                }));
            }

            let max = self.bitrate.max_kbps.load(Ordering::Relaxed);
            if gate.open && max > 0 && now - sampled.0 >= bitrate::TICK {
                let bytes = stats.video_bytes.load(Ordering::Relaxed);
                sample.sent_kbps = ((bytes - sampled.1) as f64 * 8.0 / 1000.0 / (now - sampled.0).as_secs_f64()) as u32;
                sampled = (now, bytes);
                let controller = controller.get_or_insert_with(|| {
                    let last = self.bitrate.target_kbps.load(Ordering::Relaxed);
                    Controller::new(max, if last > 0 { last } else { max }, now)
                });
                if let Some(kbps) = controller.update(now, sample) {
                    crate::log_info!(
                        "bitrate now {kbps} kbps of {max} (sent {} kbps, {:.1}% lost, queued {} ms, rtt {} ms)",
                        sample.sent_kbps,
                        sample.loss * 100.0,
                        sample.queued.as_millis(),
                        stats.rtt_ms.load(Ordering::Relaxed),
                    );
                    self.bitrate.target_kbps.store(kbps, Ordering::Relaxed);
                }
                let target = self.bitrate.target_kbps.load(Ordering::Relaxed);
                stats.target_kbps.store(if target > 0 { target } else { max }, Ordering::Relaxed);
                sample.queued = Duration::ZERO;
            }

            let wait = timeout.saturating_duration_since(now).min(Duration::from_millis(100));
            match messages.recv_timeout(wait) {
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) | Ok(Msg::SourceEnded) => {
                    return Ok("the window or screen is gone");
                }
                Ok(Msg::Failed(e)) => return Err(e.into()),
                Ok(Msg::OnGpu(on)) => stats.on_gpu.store(on, Ordering::Relaxed),
                Ok(Msg::VideoSize(width, height)) => {
                    stats.width.store(width, Ordering::Relaxed);
                    stats.height.store(height, Ordering::Relaxed);
                }
                Ok(Msg::Datagram(data, source)) => {
                    if trace {
                        eprintln!("[rx] {} bytes from {source} {}", data.len(), stun_summary(&data));
                    }
                    // Anyone can send to this port: what isn't WebRTC is ignored
                    if let Ok(contents) = data.as_slice().try_into() {
                        let receive = Receive { proto: Protocol::Udp, source, destination: local_dest, contents };
                        rtc.handle_input(Input::Receive(Instant::now(), receive))
                            .map_err(|e| format!("str0m input: {e}"))?;
                        continue;
                    }
                }
                Ok(Msg::Video { data, pts, key, queued }) => {
                    if stats.connected.load(Ordering::Relaxed) {
                        let waited = queued.elapsed();
                        sample.queued = sample.queued.max(waited);
                        stats.max_queued_ms.fetch_max(waited.as_millis() as u32, Ordering::Relaxed);
                        match gate.check(key, waited) {
                            Verdict::Skip { ask_keyframe } => {
                                if ask_keyframe {
                                    self.keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                            Verdict::Send { skipped } => {
                                unreported += skipped;
                                stats.frames_skipped.fetch_add(skipped as u64, Ordering::Relaxed);
                                if unreported > 0 && reported_at.is_none_or(|at| at.elapsed() > REPORT_EVERY) {
                                    crate::log_warn!("the upload is too slow, skipped {unreported} frames");
                                    unreported = 0;
                                    reported_at = Some(Instant::now());
                                }
                                let bytes = data.len() as u64;
                                let time =
                                    MediaTime::new((pts.as_secs_f64() * video_freq.get() as f64) as u64, video_freq);
                                rtc.writer(video_mid)
                                    .ok_or("video writer gone")?
                                    .write(video_pt, self.epoch + pts, time, Arc::<[u8]>::from(data))
                                    .map_err(|e| format!("write video: {e}"))?;
                                stats.video_frames.fetch_add(1, Ordering::Relaxed);
                                stats.video_bytes.fetch_add(bytes, Ordering::Relaxed);
                            }
                        }
                    }
                }
                Ok(Msg::Audio { data, position }) => {
                    if let Some((pt, freq)) = audio.filter(|_| stats.connected.load(Ordering::Relaxed)) {
                        let wallclock = self.epoch + Duration::from_secs_f64(position as f64 / 48_000.0);
                        rtc.writer(audio_mid)
                            .ok_or("audio writer gone")?
                            .write(pt, wallclock, MediaTime::new(position, freq), Arc::<[u8]>::from(data))
                            .map_err(|e| format!("write audio: {e}"))?;
                        stats.audio_packets.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            rtc.handle_input(Input::Timeout(Instant::now()))
                .map_err(|e| format!("str0m timeout: {e}"))?;
        }
    }
}

fn wait(
    messages: &Receiver<Msg>,
    stop: &AtomicBool,
    deadline: Option<Instant>,
    time: Duration,
) -> Option<Result<&'static str, BoxErr>> {
    let until = Instant::now() + time;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Some(Ok("stopped"));
        }
        let now = Instant::now();
        if deadline.is_some_and(|at| now >= at) {
            return Some(Ok("duration reached"));
        }
        if now >= until {
            return None;
        }
        match messages.recv_timeout((until - now).min(Duration::from_millis(100))) {
            Err(RecvTimeoutError::Disconnected) | Ok(Msg::SourceEnded) => {
                return Some(Ok("the window or screen is gone"));
            }
            Ok(Msg::Failed(e)) => return Some(Err(e.into())),
            _ => {}
        }
    }
}

/// Runs `f` when dropped.
fn scopeguard<F: FnOnce()>(f: F) -> impl Drop {
    struct Guard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for Guard<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    Guard(Some(f))
}

/// Forwards incoming datagrams to the publish loop, so it can wait on a single channel.
fn spawn_receiver(
    socket: UdpSocket,
    out: Sender<Msg>,
    stop: Arc<AtomicBool>,
) -> Result<JoinHandle<()>, BoxErr> {
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    Ok(std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop.load(Ordering::Relaxed) {
            match socket.recv_from(&mut buf) {
                Ok((n, source)) => {
                    if out.send(Msg::Datagram(buf[..n].to_vec(), source)).is_err() {
                        return;
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                // Windows reports the ICMP errors of earlier sends here, which are normal
                // while ICE probes unreachable candidates
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
    }))
}

/// The local interface address used to reach the default route (a UDP
/// "connect" to a public resolver doesn't send anything, it just asks the
/// kernel which source it would pick).
fn outbound_addr() -> Option<std::net::IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}



/// BD_TRACE: one-line STUN attribute summary for a received datagram —
/// type, username value, and which attributes are present. Lets us tell
/// "server rejected our check" (no valid pair forms) from "our check
/// never arrived" without a packet capture. Empty for non-STUN.
fn stun_summary(b: &[u8]) -> String {
    if b.len() < 20 || b[0] >> 6 != 0 {
        return String::new();
    }
    let mtype = u16::from_be_bytes([b[0], b[1]]);
    let mlen = u16::from_be_bytes([b[2], b[3]]) as usize;
    let mut off = 20usize;
    let end = (20 + mlen).min(b.len());
    let mut parts: Vec<String> = Vec::new();
    while off + 4 <= end {
        let atype = u16::from_be_bytes([b[off], b[off + 1]]);
        let alen = u16::from_be_bytes([b[off + 2], b[off + 3]]) as usize;
        let voff = off + 4;
        if voff + alen > end {
            break;
        }
        let name = match atype {
            0x0006 => "USERNAME".to_string(),
            0x0008 => "MI".to_string(),
            0x8028 => "FINGERPRINT".to_string(),
            0x0025 => "USE-CANDIDATE".to_string(),
            0x8029 => "ICE-CONTROLLED".to_string(),
            0x802A => "ICE-CONTROLLING".to_string(),
            0x0020 => "XOR-MAPPED".to_string(),
            0x0001 => "MAPPED".to_string(),
            0x0024 => "PRIORITY".to_string(),
            0x0009 => "UNKNOWN-ATTR".to_string(),
            _ => format!("0x{atype:04x}"),
        };
        if atype == 0x0006 {
            let user = String::from_utf8_lossy(&b[voff..voff + alen]);
            parts.push(format!("user={user}"));
        } else {
            parts.push(name);
        }
        off = voff + ((alen + 3) & !3);
    }
    format!("[stun type={mtype:04x} {}]", parts.join(","))
}

/// One STUN binding request -> srflx candidate on `socket`'s bound port.
/// Hand-rolled: str0m's STUN types are private, and the RFC 5389 binding
/// request/response is ~20 lines (no auth needed for plain STUN).
fn srflx_candidate(
    socket: &UdpSocket,
    stun_url: &str,
) -> Result<Option<Candidate>, Box<dyn Error + Send + Sync>> {
    let rest = stun_url
        .strip_prefix("stun:")
        .ok_or_else(|| -> Box<dyn Error + Send + Sync> { format!("not a stun url: {stun_url}").into() })?;
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_owned(), p.parse::<u16>().map_err(|_| "bad stun port")?)
        }
        _ => (rest.to_owned(), 3478),
    };
    let server: std::net::SocketAddr = {
        use std::net::ToSocketAddrs;
        let addrs: Vec<std::net::SocketAddr> =
            format!("{host}:{port}").to_socket_addrs().map_err(|e| format!("stun server {stun_url}: {e}"))?.collect();
        // Our socket is IPv4; getaddrinfo commonly returns the IPv6 answer
        // first (stun.l.google.com does), which fails every send. Prefer the
        // first address whose family matches the bound socket.
        let bound_v6 = socket.local_addr().map(|a| a.is_ipv6()).unwrap_or(false);
        addrs
            .into_iter()
            .find(|a| a.is_ipv6() == bound_v6)
            .or_else(|| format!("{host}:{port}").to_socket_addrs().ok().and_then(|mut it| it.next()))
            .ok_or_else(|| -> Box<dyn Error + Send + Sync> { format!("stun host did not resolve: {host}").into() })?
    };

    // Binding request: type 0x0001, length 0, magic cookie, random txn id.
    let mut req = Vec::with_capacity(20);
    req.extend_from_slice(&0x0001u16.to_be_bytes());
    req.extend_from_slice(&0u16.to_be_bytes());
    req.extend_from_slice(&0x2112A442u32.to_be_bytes());
    let mut txn = [0u8; 12];
    // Cheap entropy: time + pid; uniqueness is all STUN needs here.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
        ^ (std::process::id() as u64) << 32;
    txn[..8].copy_from_slice(&seed.to_be_bytes());
    req.extend_from_slice(&txn);

    socket.set_read_timeout(Some(Duration::from_secs(3))).ok();
    socket.send_to(&req, server)?;
    let mut buf = [0u8; 2048];
    let (n, src) = match socket.recv_from(&mut buf) {
        Ok(v) => v,
        Err(_) => return Ok(None),
    };
    if src != server || n < 20 {
        return Ok(None);
    }
    // Transaction id must match.
    if buf[8..20] != txn[..] {
        return Ok(None);
    }
    if u16::from_be_bytes([buf[0], buf[1]]) != 0x0101 {
        return Ok(None); // not a success binding response
    }
    // Walk attributes looking for XOR-MAPPED-ADDRESS (0x0020) or MAPPED (0x0001).
    let mut off = 20usize;
    let total_len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let end = (20 + total_len).min(n);
    let mut mapped: Option<std::net::SocketAddr> = None;
    let mut xor: Option<std::net::SocketAddr> = None;
    while off + 4 <= end {
        let atype = u16::from_be_bytes([buf[off], buf[off + 1]]);
        let alen = u16::from_be_bytes([buf[off + 2], buf[off + 3]]) as usize;
        let voff = off + 4;
        if voff + alen > end {
            break;
        }
        if (atype == 0x0020 || atype == 0x0001) && alen >= 8 {
            let family = buf[voff + 1];
            if family == 0x01 {
                let port = u16::from_be_bytes([buf[voff + 2], buf[voff + 3]]);
                let mut ip = [buf[voff + 4], buf[voff + 5], buf[voff + 6], buf[voff + 7]];
                let port = if atype == 0x0020 { port ^ 0x2112 } else { port };
                if atype == 0x0020 {
                    let cookie = 0x2112A442u32.to_be_bytes();
                    for i in 0..4 {
                        ip[i] ^= cookie[i];
                    }
                    xor = Some(std::net::SocketAddr::from((std::net::Ipv4Addr::from(ip), port)));
                } else {
                    mapped = Some(std::net::SocketAddr::from((std::net::Ipv4Addr::from(ip), port)));
                }
            }
        }
        off = voff + ((alen + 3) & !3);
    }
    match xor.or(mapped) {
        Some(addr) => {
            let base = socket.local_addr().map_err(|e| format!("local addr: {e}"))?;
            let c = Candidate::server_reflexive(addr, base, "udp")
                .map_err(|e| format!("srflx candidate: {e}"))?;
            Ok(Some(c))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRESH: Duration = Duration::from_millis(20);
    const LATE: Duration = Duration::from_millis(600);

    #[test]
    fn starts_on_a_keyframe() {
        let mut gate = Gate::default();
        assert!(matches!(gate.check(false, FRESH), Verdict::Skip { ask_keyframe: false }));
        assert!(matches!(gate.check(true, FRESH), Verdict::Send { skipped: 0 }));
        assert!(matches!(gate.check(false, FRESH), Verdict::Send { skipped: 0 }));
    }

    #[test]
    fn skips_late_frames_until_a_fresh_keyframe() {
        let mut gate = Gate::default();
        gate.check(true, FRESH);
        assert!(matches!(gate.check(false, LATE), Verdict::Skip { ask_keyframe: true }));
        assert!(matches!(gate.check(false, LATE), Verdict::Skip { ask_keyframe: false }));
        assert!(matches!(gate.check(true, LATE), Verdict::Skip { ask_keyframe: true }));
        assert!(matches!(gate.check(false, FRESH), Verdict::Skip { ask_keyframe: false }));
        assert!(matches!(gate.check(true, FRESH), Verdict::Send { skipped: 4 }));
    }
}
