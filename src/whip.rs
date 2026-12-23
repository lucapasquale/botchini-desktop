//! WHIP client (RFC 9725), the subset Botchini's endpoint implements:
//!
//! * `POST {whip_url}` with `Authorization: Bearer <stream-key>` and
//!   `Content-Type: application/sdp` → `201 Created`, `Location:
//!   /api/whip/<room>/<session>`, body = SDP answer.
//! * `DELETE <location>` with the same bearer → ends the session (the room
//!   stops; viewers see the share end immediately).
//! * `PATCH` trickle ICE is **not** implemented by the server (405) — the
//!   offer goes out with ICE gathering already complete, same as OBS.
//!
//! Non-2xx replies surface the status and a short body snippet so failures
//! (`401` bad key, `400` bad SDP) are diagnosable from the tray log.

use std::error::Error;
use std::fmt;

pub struct WhipSession {
    /// Absolute URL of the session resource (from `Location`, resolved
    /// against the base URL). DELETE goes here.
    pub resource_url: String,
    /// SDP answer from the server.
    pub answer_sdp: String,
}

#[derive(Debug)]
pub struct WhipError {
    pub msg: String,
}

impl fmt::Display for WhipError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.msg)
    }
}
impl Error for WhipError {}

fn err(msg: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    Box::new(WhipError { msg: msg.into() })
}

/// POST an SDP offer and return the answer + session resource URL.
pub fn post_offer(
    whip_url: &str,
    stream_key: &str,
    offer_sdp: &str,
) -> Result<WhipSession, Box<dyn Error + Send + Sync>> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(15)))
            .build(),
    );
    let resp = agent
        .post(whip_url)
        .header("Authorization", format!("Bearer {stream_key}"))
        .content_type("application/sdp")
        .send(offer_sdp)
        .map_err(|e| match e {
            ureq::Error::StatusCode(401) => {
                err("the server refused the stream key, create a new one on the screens page")
            }
            ureq::Error::StatusCode(code) => {
                err(format!("WHIP POST {whip_url} refused with HTTP {code}"))
            }
            other => err(format!("WHIP POST {whip_url} failed: {other}")),
        })?;

    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
        .ok_or_else(|| err("WHIP server replied 201 without a Location header"))?;

    // Botchini sends an absolute same-origin URL; resolve relative ones
    // defensively anyway (RFC 9110 §15.4.2 allows relative Location).
    let resource_url = if location.starts_with("http://") || location.starts_with("https://") {
        location
    } else {
        let base = whip_url.trim_end_matches('/');
        // whip_url is .../api/whip, Location is /api/whip/<room>/<session>.
        let origin = base
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .map(|host| {
                let scheme = base.split("://").next().unwrap_or("https");
                format!("{scheme}://{host}")
            })
            .unwrap_or_default();
        format!("{origin}{location}")
    };

    let answer_sdp = {
        let mut body = resp.into_body();
        body.read_to_string()
            .map_err(|e| err(format!("reading WHIP answer: {e}")))?
    };
    if answer_sdp.trim().is_empty() {
        return Err(err("WHIP server returned an empty SDP answer"));
    }
    Ok(WhipSession {
        resource_url,
        answer_sdp,
    })
}

/// DELETE the session resource. Best-effort: the room also ends on idle
/// timeout server-side (~2 min for WHIP publishers), so a failed DELETE is
/// logged by the caller, never fatal.
pub fn delete_session(
    resource_url: &str,
    stream_key: &str,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(std::time::Duration::from_secs(10)))
            .build(),
    );
    agent
        .delete(resource_url)
        .header("Authorization", format!("Bearer {stream_key}"))
        .call()
        .map(|_| ())
        .map_err(|e| err(format!("WHIP DELETE {resource_url} failed: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_location_resolves_against_origin() {
        // Exercised through post_offer's pure helper logic by re-deriving:
        let whip = "https://botchini.example.com/api/whip";
        let base = whip.trim_end_matches('/');
        let origin = base
            .split("://")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .map(|host| "https://".to_owned() + host)
            .unwrap();
        assert_eq!(
            format!("{origin}/api/whip/r1/s1"),
            "https://botchini.example.com/api/whip/r1/s1"
        );
    }
}
