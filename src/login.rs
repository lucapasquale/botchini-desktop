use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Value};

use crate::BoxErr;

const TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REQUEST_BYTES: usize = 16 * 1024;

#[derive(Debug, PartialEq)]
pub struct Login {
    pub stream_key: String,
    pub server: String,
    pub user: String,
}

pub fn run(
    whip_url: &str,
    cancel: &AtomicBool,
    open_browser: impl FnOnce(&str) -> Result<(), BoxErr>,
) -> Result<Login, BoxErr> {
    let base = whip_url
        .trim_end_matches('/')
        .strip_suffix("/api/whip")
        .ok_or("this server address doesn't support Discord login")?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    listener.set_nonblocking(true)?;
    let (state, verifier) = (random_token()?, random_token()?);
    let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
    let port = listener.local_addr()?.port();

    open_browser(&format!("{base}/auth/desktop?port={port}&state={state}&code_challenge={challenge}"))?;

    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return Err("canceled".into());
        }
        let Ok((mut stream, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let Some(code) = read_target(&mut stream).and_then(|target| callback_code(&target, &state)) else {
            respond(&mut stream, "404 Not Found", "Not found.");
            continue;
        };
        let result = exchange(base, &code, &verifier).and_then(|login| {
            if cancel.load(Ordering::Relaxed) { Err("canceled".into()) } else { Ok(login) }
        });
        match &result {
            Ok(_) => respond(&mut stream, "200 OK", "You're logged in. Go back to Botchini Desktop."),
            Err(_) => respond(&mut stream, "502 Bad Gateway", "The login failed. Try again from Botchini Desktop."),
        }
        return result;
    }
    Err("it took too long, try again".into())
}

pub fn user_name(whip_url: &str, stream_key: &str) -> Result<String, ureq::Error> {
    let base = whip_url.trim_end_matches('/').trim_end_matches("/api/whip");
    let body = agent()
        .get(format!("{base}/api/desktop/account"))
        .header("Authorization", format!("Bearer {stream_key}"))
        .call()?
        .into_body()
        .read_to_string()?;
    let reply: Value = serde_json::from_str(&body).unwrap_or_default();
    Ok(reply["user"].as_str().unwrap_or_default().to_owned())
}

fn agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).build(),
    )
}

fn random_token() -> Result<String, BoxErr> {
    let mut bytes = [0u8; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| "no secure random numbers")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn read_target(stream: &mut TcpStream) -> Option<String> {
    stream.set_nonblocking(false).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.set_write_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 || request.len() + read > MAX_REQUEST_BYTES {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
    }
    let request = String::from_utf8_lossy(&request);
    Some(request.strip_prefix("GET ")?.split(' ').next()?.to_owned())
}

fn callback_code(target: &str, state: &str) -> Option<String> {
    let query = target.strip_prefix("/callback?")?;
    let param = |name| query.split('&').filter_map(|p| p.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v);
    if param("state")? != state {
        return None;
    }
    param("code").filter(|code| !code.is_empty()).map(str::to_owned)
}

fn respond(stream: &mut TcpStream, status: &str, text: &str) {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Botchini Desktop</title>\
         <body style=\"font:20px system-ui;text-align:center;padding-top:20vh;color-scheme:dark light\">{text}"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
}

fn exchange(base: &str, code: &str, verifier: &str) -> Result<Login, BoxErr> {
    let body = agent()
        .post(format!("{base}/api/desktop/stream_key"))
        .content_type("application/json")
        .send(json!({ "code": code, "code_verifier": verifier }).to_string())
        .map_err(|e| match e {
            ureq::Error::StatusCode(401) => "the login expired, try again".to_owned(),
            other => format!("the server didn't answer: {other}"),
        })?
        .into_body()
        .read_to_string()?;
    let reply: Value = serde_json::from_str(&body)?;
    let field = |name: &str| {
        reply[name].as_str().filter(|v| !v.is_empty()).map(str::to_owned).ok_or("unexpected reply from the server")
    };
    Ok(Login { stream_key: field("stream_key")?, server: field("server")?, user: field("user")? })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn param<'a>(url: &'a str, name: &str) -> &'a str {
        url.split_once('?').unwrap().1.split('&').find_map(|p| p.strip_prefix(&format!("{name}="))).unwrap()
    }

    fn get(port: &str, target: &str) -> String {
        let mut stream = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        write!(stream, "GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).unwrap();
        reply
    }

    fn serve_once(status: &'static str, reply: &'static str) -> (String, std::thread::JoinHandle<Value>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let whip_url = format!("http://{}/api/whip", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 2048];
            while !request.ends_with(b"}") {
                let read = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..read]);
            }
            write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                .unwrap();
            let request = String::from_utf8(request).unwrap();
            assert!(request.starts_with("POST /api/desktop/stream_key "));
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
        });
        (whip_url, thread)
    }

    #[test]
    fn trades_the_browser_code_for_a_stream_key() {
        let (whip_url, server) = serve_once("200 OK", r#"{"stream_key":"k","server":"Alpha","user":"Ana"}"#);
        let mut opened = String::new();
        let mut browser = None;
        let login = run(&whip_url, &AtomicBool::new(false), |url| {
            opened = url.to_owned();
            let (port, state) = (param(url, "port").to_owned(), param(url, "state").to_owned());
            browser = Some(std::thread::spawn(move || {
                assert!(get(&port, "/favicon.ico").starts_with("HTTP/1.1 404"));
                assert!(get(&port, "/callback?code=evil&state=wrong").starts_with("HTTP/1.1 404"));
                assert!(get(&port, &format!("/callback?code=a.b-c&state={state}")).starts_with("HTTP/1.1 200"));
            }));
            Ok(())
        })
        .unwrap();
        browser.unwrap().join().unwrap();

        assert_eq!(login, Login { stream_key: "k".into(), server: "Alpha".into(), user: "Ana".into() });
        assert!(opened.starts_with(whip_url.strip_suffix("/api/whip").unwrap()));
        let sent = server.join().unwrap();
        assert_eq!(sent["code"], "a.b-c");
        let verifier = sent["code_verifier"].as_str().unwrap();
        let challenge = URL_SAFE_NO_PAD.encode(digest(&SHA256, verifier.as_bytes()));
        assert_eq!(param(&opened, "code_challenge"), challenge);
        assert_eq!(challenge.len(), 43);
    }

    #[test]
    fn a_refused_code_fails_the_login() {
        let (whip_url, _server) = serve_once("401 Unauthorized", r#"{"error":"invalid_code"}"#);
        let error = run(&whip_url, &AtomicBool::new(false), |url| {
            let (port, state) = (param(url, "port").to_owned(), param(url, "state").to_owned());
            std::thread::spawn(move || get(&port, &format!("/callback?code=a&state={state}")));
            Ok(())
        })
        .unwrap_err();
        assert!(error.to_string().contains("expired"));
    }

    #[test]
    fn asks_the_server_who_owns_the_key() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let whip_url = format!("http://{}/api/whip/", server.local_addr().unwrap());
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = vec![0u8; 4096];
            let read = stream.read(&mut request).unwrap();
            let reply = r#"{"user":"Ana"}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                .unwrap();
            String::from_utf8_lossy(&request[..read]).to_lowercase()
        });
        assert_eq!(user_name(&whip_url, "k").unwrap(), "Ana");
        let request = thread.join().unwrap();
        assert!(request.starts_with("get /api/desktop/account "));
        assert!(request.contains("authorization: bearer k"));
    }

    #[test]
    fn can_be_canceled() {
        let error = run("http://localhost/api/whip", &AtomicBool::new(true), |_| Ok(())).unwrap_err();
        assert_eq!(error.to_string(), "canceled");
    }
}
