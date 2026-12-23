//! The WebRTC publisher loop (str0m, sans-IO).
//!
//! Owns one UDP socket and interleaves three things on a single thread:
//! outbound/inbound RTC traffic, inbound keyframe requests (PLI from the
//! server becomes "encode a keyframe next"), and frame production from the
//! [`FrameSink`]. [`run`](Publisher::run) returns when the sink says it is
//! done (window closed), the deadline passes, or the stop flag flips — and
//! ends the WHIP session with `DELETE` on the way out.

use std::error::Error;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind};
use str0m::media::{MediaTime, Pt};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, RtcConfig};

use crate::whip;

/// What the publisher pulls encoded video from. The spike's test pattern and
/// the Windows capture both implement it; audio joins in milestone 2.
pub trait FrameSink {
    /// Encoded access unit in Annex-B, its presentation offset from session
    /// start, and whether it is a keyframe. `None` = source finished.
    fn produce(&mut self, now: Instant) -> Option<(Vec<u8>, Duration, bool)>;
    /// PLI from a viewer: ask the source to emit a keyframe next.
    fn request_keyframe(&mut self) {}
    fn width(&self) -> u32;
    fn height(&self) -> u32;
    fn fps(&self) -> u32;
}

pub struct Publisher {
    whip_url: String,
    stream_key: String,
    stun: Vec<String>,
    frames_sent: u64,
    keyframes_requested: u64,
    session: Option<whip::WhipSession>,
}

impl Publisher {
    pub fn new(
        whip_url: &str,
        stream_key: &str,
        stun: &[String],
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        Ok(Self {
            whip_url: whip_url.to_owned(),
            stream_key: stream_key.to_owned(),
            stun: stun.to_vec(),
            frames_sent: 0,
            keyframes_requested: 0,
            session: None,
        })
    }

    pub fn frames_sent(&self) -> u64 {
        self.frames_sent
    }
    pub fn keyframes_requested(&self) -> u64 {
        self.keyframes_requested
    }

    /// Publish until the sink ends, the deadline passes, or `stop` flips.
    /// Performs the WHIP handshake synchronously first.
    pub fn run(
        &mut self,
        source: &mut dyn FrameSink,
        stop: Arc<AtomicBool>,
        deadline: Option<Instant>,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let fps = source.fps().max(1);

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
            .enable_h264(true)
            .enable_opus(false, false)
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
                Ok(None) => eprintln!("warning: no srflx candidate via {stun}"),
                Err(e) => eprintln!("warning: STUN {stun} failed: {e}"),
            }
        }

        let mut changes = rtc.sdp_api();
        let mid = changes.add_media(
            MediaKind::Video,
            Direction::SendOnly,
            Some("botchini-desktop".into()),
            Some("botchini-desktop".into()),
            None,
        );

        let (offer, pending) = changes
            .apply()
            .ok_or_else(|| "str0m produced no offer".to_string())?;
        let offer_sdp = offer.to_sdp_string();
        let offer_sdp = offer_sdp.replace("a=setup:actpass", "a=setup:active");
        if std::env::var("BD_TRACE").is_ok() {
            eprintln!("[trace] offer setup rewritten to active");
        }

        let session = whip::post_offer(&self.whip_url, &self.stream_key, &offer_sdp)?;
        crate::log_info!("WHIP session live: {}", session.resource_url);

        // SDP role fix (offer side, above): with our offer forced to
        // `a=setup:active`, ex_webrtc answers `a=setup:passive` (DTLS
        // server) and str0m inverts that to active (DTLS client) — the
        // complementary pair instead of two clients. The answer is used
        // verbatim; no rewriting here.
        let answer = SdpAnswer::from_sdp_string(&session.answer_sdp)
            .map_err(|e| format!("parsing WHIP answer SDP: {e}"))?;
        rtc.sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| {
                let shown: String = session.answer_sdp.chars().take(600).collect();
                format!("accepting WHIP answer: {e}\n--- answer (first 600 chars) ---\n{shown}")
            })?;

        let answer_sdp_owned = session.answer_sdp.clone();
        self.session = Some(session);

        // Payload type + clock for H.264 from the negotiated params.
        let (video_pt, video_freq) = {
            let w = rtc.writer(mid).ok_or("writer missing after negotiation")?;
            let p = w
                .payload_params()
                .find(|p| p.spec().codec == Codec::H264)
                .ok_or("server did not negotiate H.264")?;
            (p.pt(), p.spec().clock_rate)
        };

        let started = Instant::now();
        let frame_dur = Duration::from_secs_f64(1.0 / fps as f64);
        let mut next_frame_at = started;
        let mut frame_index: u64 = 0;
        let mut connected = false;
        let dtls_active = Arc::new(AtomicBool::new(false));
        {
            let sdp = &answer_sdp_owned;
            if sdp.contains("a=setup:active") { dtls_active.store(true, Ordering::Relaxed); }
            if std::env::var("BD_TRACE").is_ok() {
                let setup_line = sdp.lines().find(|l| l.contains("a=setup:")).unwrap_or("(none)");
                eprintln!("[trace] answer setup line: {} -> str0m role: {}", setup_line.trim(), if dtls_active.load(Ordering::Relaxed) { "passive (invert active)" } else { "active" });
            }
        }
        let mut buf = vec![0u8; 2048];

        let result = 'outer: loop {
            if stop.load(Ordering::Relaxed) {
                crate::log_info!("stop requested");
                break 'outer Ok(());
            }
            if let Some(dl) = deadline {
                if Instant::now() >= dl {
                    crate::log_info!("duration reached");
                    break 'outer Ok(());
                }
            }

            // Drain str0m outputs first (sockets, events), non-blocking.
            let mut disconnected = false;
            loop {
                match rtc.poll_output() {
                    Ok(Output::Transmit(t)) => {
                        if std::env::var("BD_TRACE").is_ok() {
                            eprintln!("[tx] {} bytes -> {} first={:02x} {}", t.contents.len(), t.destination, t.contents.first().copied().unwrap_or(0), stun_summary(&t.contents));
                            if t.contents.first() == Some(&22) {
                                eprintln!("[tx-dtls] {}", hex_dump(&t.contents));
                            }
                        }
                        // str0m can emit a transmit to an IPv6 destination on
                        // a v4 socket (or a 0.0.0.0 placeholder) — skip those
                        // instead of dying; the v4 pair carries the session.
                        let _ = socket.send_to(&t.contents, t.destination);
                    }
                    Ok(Output::Event(Event::Connected)) => {
                        eprintln!("[trace] Event::Connected  dtls_active={}", dtls_active.load(Ordering::Relaxed));
                        if !connected {
                            connected = true;
                            crate::log_info!("ICE connected");
                        }
                    }
                    Ok(Output::Event(Event::IceConnectionStateChange(
                        IceConnectionState::Disconnected,
                    ))) => {
                        disconnected = true;
                        break;
                    }
                    Ok(Output::Event(Event::KeyframeRequest(req))) => {
                        source.request_keyframe();
                        eprintln!("[trace] KeyframeRequest");
                        if req.mid == mid {
                            self.keyframes_requested += 1;
                        }
                    }
                    Ok(Output::Event(_)) => {}
                    Ok(Output::Timeout(_)) => break,
                    Err(e) => break 'outer Err(Box::<dyn Error + Send + Sync>::from(format!("str0m poll: {e}"))),
                }
            }
            if disconnected {
                crate::log_warn!("ICE disconnected — ending publish");
                break 'outer Ok(());
            }

            // Produce a frame when due (str0m drops writes before Connected).
            let now = Instant::now();
            if connected && now >= next_frame_at {
                match source.produce(now) {
                    Some((data, pts, _is_key)) => {
                        // Capture returns `Some(empty)` while its encoder
                        // primes (no AU yet) — skip the tick instead of
                        // publishing a zero-length frame.
                        if data.is_empty() {
                            next_frame_at = now + frame_dur;
                        } else {
                            let rtp_time = MediaTime::new(
                                (pts.as_secs_f64() * video_freq.get() as f64) as u64,
                                video_freq,
                            );
                            let w = rtc.writer(mid).ok_or("writer gone")?;
                            w.write(video_pt, now, rtp_time, Arc::<[u8]>::from(data))
                                .map_err(|e| format!("write frame: {e}"))?;
                            self.frames_sent += 1;
                            frame_index += 1;
                            next_frame_at = started + frame_dur * (frame_index as u32 + 1);
                            if next_frame_at <= now {
                                next_frame_at = now + frame_dur;
                            }
                        }
                    }
                    None => {
                        crate::log_info!("frame source finished (window closed)");
                        break 'outer Ok(());
                    }
                }
            }

            // Wait for UDP input or the next str0m timeout, whichever first.
            let timeout = match rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    let d = t.saturating_duration_since(Instant::now());
                    let until_frame = next_frame_at.saturating_duration_since(Instant::now());
                    d.min(until_frame).max(Duration::from_millis(1))
                }
                Ok(Output::Transmit(t)) => {
                    let _ = socket.send_to(&t.contents, t.destination);
                    continue 'outer;
                }
                Ok(Output::Event(_)) => continue 'outer,
                Err(e) => break 'outer Err(Box::<dyn Error + Send + Sync>::from(format!("str0m poll: {e}"))),
            };
            socket.set_read_timeout(Some(timeout))?;
            match socket.recv_from(&mut buf) {
                Ok((n, src)) => {
                    if std::env::var("BD_TRACE").is_ok() {
                        eprintln!("[rx] {} bytes from {} first={:02x} dtls_active={} {}", n, src, buf.first().copied().unwrap_or(0), dtls_active.load(Ordering::Relaxed), stun_summary(&buf[..n]));
                    }
                    let contents = str0m::net::DatagramRecv::try_from(&buf[..n])
                        .map_err(|e| format!("datagram parse: {e}"))?;
                    rtc.handle_input(Input::Receive(
                        Instant::now(),
                        str0m::net::Receive {
                            proto: str0m::net::Protocol::Udp,
                            source: src,
                            destination: local_dest,
                            contents,
                        },
                    ))
                    .map_err(|e| format!("str0m input: {e}"))?;
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    rtc.handle_input(Input::Timeout(Instant::now()))
                        .map_err(|e| format!("str0m timeout: {e}"))?;
                }
                Err(e) => break 'outer Err(Box::new(e)),
            }
        };

        self.end_session();
        result
    }

    fn end_session(&mut self) {
        if let Some(s) = self.session.take() {
            match whip::delete_session(&s.resource_url, &self.stream_key) {
                Ok(()) => eprintln!("WHIP session ended (DELETE {})", s.resource_url),
                Err(e) => eprintln!("warning: {e} (server will idle the room out)"),
            }
        }
    }
}


/// The local interface address used to reach the default route (a UDP
/// "connect" to a public resolver doesn't send anything, it just asks the
/// kernel which source it would pick).
fn outbound_addr() -> Option<std::net::IpAddr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}



/// Hex dump helper for BD_TRACE on DTLS records.
fn hex_dump(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 3);
    for (i, x) in b.iter().enumerate() {
        if i > 0 { s.push(' '); }
        s.push_str(&format!("{x:02x}"));
    }
    s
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

// Referenced to pin the negotiated PT type in signatures.
#[allow(dead_code)]
fn _pt_type(_: Pt) {}
