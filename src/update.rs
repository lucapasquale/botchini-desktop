use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::Value;

use crate::BoxErr;

pub const LATEST_RELEASE_URL: &str = "https://api.github.com/repos/lucapasquale/botchini-desktop/releases/latest";
pub const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);
#[cfg(windows)]
pub const HIDDEN_ARG: &str = "--tray";
#[cfg(windows)]
const ASSET: &str = "botchini-desktop.exe";
#[cfg(target_os = "macos")]
const ASSET: &str = "botchini-desktop-macos.zip";
#[cfg(target_os = "linux")]
const ASSET: &str = "botchini-desktop.AppImage";
const MAX_SIZE: u64 = 100 * 1024 * 1024;
const RESTARTED: &str = "BOTCHINI_DESKTOP_RESTARTED";
#[cfg(windows)]
const ANNOUNCE: &str = "BOTCHINI_DESKTOP_ANNOUNCE_UPDATE";

pub struct Update {
    pub version: String,
    exe: PathBuf,
}

impl Update {
    #[cfg(target_os = "macos")]
    pub fn restart(&self) -> std::io::Result<()> {
        Command::new("open").arg("-n").arg(&self.exe).arg("--args").args(std::env::args_os().skip(1)).spawn().map(drop)
    }

    #[cfg(target_os = "linux")]
    pub fn restart(&self) -> std::io::Result<()> {
        Command::new(&self.exe).args(std::env::args_os().skip(1)).env(RESTARTED, &self.version).spawn().map(drop)
    }

    #[cfg(windows)]
    pub fn restart(&self, announce: bool) -> std::io::Result<()> {
        let args = std::env::args_os().skip(1).filter(|arg| arg != HIDDEN_ARG);
        let mut command = Command::new(&self.exe);
        command.args(args).arg(HIDDEN_ARG).env(RESTARTED, &self.version).env_remove(ANNOUNCE);
        if announce {
            command.env(ANNOUNCE, &self.version);
        }
        command.spawn().map(drop)
    }
}

#[cfg(windows)]
pub fn should_announce() -> bool {
    std::env::var(ANNOUNCE).is_ok_and(|version| version == env!("CARGO_PKG_VERSION"))
}

#[cfg(not(windows))]
#[derive(Debug)]
pub struct Blocked(String);

#[cfg(not(windows))]
impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(not(windows))]
impl std::error::Error for Blocked {}

#[derive(Debug, PartialEq)]
struct Release {
    version: String,
    url: String,
    sha256: String,
}

pub fn install_latest(release_url: &str) -> Result<Option<Update>, BoxErr> {
    let Some(exe) = installed()?.filter(|_| release_url != "off") else { return Ok(None) };
    let latest = serde_json::from_slice(&get(release_url, Duration::from_secs(15))?)?;
    let Some(release) = newer_release(&latest, env!("CARGO_PKG_VERSION"))? else {
        return Ok(None);
    };
    if std::env::var(RESTARTED).is_ok_and(|version| version == release.version) {
        return Ok(None);
    }
    crate::log_info!("updating to {}", release.version);
    let new = get(&release.url, Duration::from_secs(300))?;
    if sha256(&new) != release.sha256 {
        return Err("the download doesn't match the release's SHA-256".into());
    }
    #[cfg(windows)]
    replace(&exe, &new)?;
    #[cfg(not(windows))]
    replace(&exe, &new).map_err(|e| match e.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            Blocked(format!("move the app to a folder you can change, now in {}", exe.parent().unwrap_or(&exe).display()))
                .into()
        }
        _ => BoxErr::from(e),
    })?;
    Ok(Some(Update { version: release.version, exe }))
}

#[cfg(windows)]
fn installed() -> Result<Option<PathBuf>, BoxErr> {
    Ok(Some(std::env::current_exe()?).filter(|exe| !is_backup(exe)))
}

#[cfg(target_os = "linux")]
fn installed() -> Result<Option<PathBuf>, BoxErr> {
    Ok(std::env::var_os("APPIMAGE").map(PathBuf::from))
}

#[cfg(target_os = "macos")]
fn installed() -> Result<Option<PathBuf>, BoxErr> {
    let exe = std::env::current_exe()?;
    let bundle = exe.ancestors().find(|path| path.extension().is_some_and(|extension| extension == "app"));
    if bundle.is_some_and(|bundle| bundle.to_string_lossy().contains("/AppTranslocation/")) {
        return Err(Blocked("move Botchini Desktop to the Applications folder".into()).into());
    }
    Ok(bundle.map(PathBuf::from))
}

fn get(url: &str, timeout: Duration) -> Result<Vec<u8>, BoxErr> {
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder().timeout_global(Some(timeout)).user_agent("botchini-desktop").build(),
    );
    let mut response = agent.get(url).call()?;
    Ok(response.body_mut().with_config().limit(MAX_SIZE).read_to_vec()?)
}

fn newer_release(latest: &Value, current: &str) -> Result<Option<Release>, BoxErr> {
    let tag = latest["tag_name"].as_str().ok_or("the release has no tag")?;
    let version = tag.trim_start_matches('v');
    if parse_version(version) <= parse_version(current) {
        return Ok(None);
    }
    let asset = latest["assets"]
        .as_array()
        .and_then(|assets| assets.iter().find(|a| a["name"] == ASSET))
        .ok_or_else(|| format!("{tag} has no {ASSET}"))?;
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .ok_or_else(|| format!("{tag} has no SHA-256"))?;
    Ok(Some(Release {
        version: version.to_owned(),
        url: asset["browser_download_url"].as_str().ok_or("the asset has no URL")?.to_owned(),
        sha256: sha256.to_owned(),
    }))
}

fn parse_version(version: &str) -> Option<[u32; 3]> {
    let parts: Vec<u32> = version.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    parts.try_into().ok()
}

fn sha256(data: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, data);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(any(windows, test))]
fn is_backup(exe: &Path) -> bool {
    exe.file_stem().is_some_and(|stem| stem.to_string_lossy().ends_with(".old"))
}

#[cfg(target_os = "linux")]
fn replace(app_image: &Path, new: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let staged = app_image.with_extension("new");
    std::fs::write(&staged, new)?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    std::fs::rename(&staged, app_image)
}

#[cfg(target_os = "macos")]
fn replace(bundle: &Path, new: &[u8]) -> std::io::Result<()> {
    let (folder, name) = (bundle.parent().unwrap_or(Path::new("/")), bundle.file_name().unwrap_or_default());
    let staging = folder.join(format!(".botchini-desktop-update-{}", std::process::id()));
    std::fs::create_dir(&staging)?;
    let result = swap_bundle(bundle, new, &staging, &staging.join("new").join(name));
    let _ = std::fs::remove_dir_all(&staging);
    result
}

#[cfg(target_os = "macos")]
fn swap_bundle(bundle: &Path, new: &[u8], staging: &Path, unpacked: &Path) -> std::io::Result<()> {
    let (zip, previous) = (staging.join("new.zip"), staging.join("previous.app"));
    std::fs::write(&zip, new)?;
    let status = Command::new("ditto").args(["-x", "-k"]).arg(&zip).arg(staging.join("new")).status()?;
    if !status.success() {
        return Err(std::io::Error::other("could not unpack the update"));
    }
    let app = std::fs::read_dir(staging.join("new"))?
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.extension().is_some_and(|extension| extension == "app"))
        .ok_or_else(|| std::io::Error::other("the update has no app"))?;
    if app != unpacked {
        std::fs::rename(&app, unpacked)?;
    }
    std::fs::rename(bundle, &previous)?;
    std::fs::rename(unpacked, bundle).inspect_err(|_| {
        let _ = std::fs::rename(&previous, bundle);
    })
}

#[cfg(windows)]
fn replace(exe: &Path, new: &[u8]) -> std::io::Result<()> {
    replace_exe(exe, new)
}

#[cfg(any(windows, test))]
fn replace_exe(exe: &Path, new: &[u8]) -> std::io::Result<()> {
    let (staged, backup) = (exe.with_extension("new.exe"), exe.with_extension("old.exe"));
    std::fs::write(&staged, new)?;
    std::fs::rename(exe, &backup)?;
    std::fs::rename(&staged, exe).inspect_err(|_| {
        let _ = std::fs::rename(&backup, exe);
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn latest(tag: &str) -> Value {
        json!({
            "tag_name": tag,
            "assets": [
                {"name": "other.gz", "digest": "sha256:00", "browser_download_url": "https://x/other.gz"},
                {"name": ASSET, "digest": "sha256:ab", "browser_download_url": "https://x/app.exe"},
            ],
        })
    }

    #[test]
    fn only_newer_versions_are_installed() {
        let release = newer_release(&latest("v0.10.0"), "0.9.1").unwrap().unwrap();
        assert_eq!(
            release,
            Release { version: "0.10.0".into(), url: "https://x/app.exe".into(), sha256: "ab".into() }
        );
        for tag in ["v0.9.1", "v0.1.3", "v0.10.0-macos", "nightly"] {
            assert_eq!(newer_release(&latest(tag), "0.9.1").unwrap(), None, "{tag}");
        }
    }

    #[test]
    fn a_release_without_a_digest_is_refused() {
        let mut release = latest("v1.0.0");
        release["assets"][1]["digest"] = Value::Null;
        assert!(newer_release(&release, "0.9.1").is_err());
    }

    #[test]
    fn replacing_keeps_the_previous_exe() {
        let dir = std::env::temp_dir().join(format!("botchini-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("botchini-desktop.exe");
        std::fs::write(&exe, "one").unwrap();
        replace_exe(&exe, b"two").unwrap();
        replace_exe(&exe, b"three").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"three");
        assert_eq!(std::fs::read(dir.join("botchini-desktop.old.exe")).unwrap(), b"two");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        assert!(is_backup(&dir.join("botchini-desktop.old.exe")) && !is_backup(&exe));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_new_app_image_can_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("botchini-app-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let app = dir.join(ASSET);
        std::fs::write(&app, "one").unwrap();
        replace(&app, b"two").unwrap();
        assert_eq!(std::fs::read(&app).unwrap(), b"two");
        assert_eq!(std::fs::metadata(&app).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(sha256(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
