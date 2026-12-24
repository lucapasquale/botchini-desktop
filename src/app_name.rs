use std::path::Path;

use crate::league;
use crate::window::WindowInfo;

#[derive(Default)]
struct Version {
    description: String,
    product: String,
}

pub fn of(window: &WindowInfo) -> Option<String> {
    let name = steam_game(&window.path).unwrap_or_else(|| pick(window, version(&window.path)));
    let name = clean(&name);
    (!name.is_empty()).then_some(name)
}

fn pick(window: &WindowInfo, version: Version) -> String {
    let title = clean(&window.title);
    if league::is_league(window) {
        return "League of Legends".into();
    }
    if window.process.to_ascii_lowercase().starts_with("java") && title.starts_with("Minecraft") {
        return "Minecraft".into();
    }
    let stem = window.process.rsplit_once('.').map_or(window.process.as_str(), |(stem, _)| stem);
    let name = [version.description, version.product, stem.to_owned()]
        .iter()
        .map(|name| clean(name))
        .find(|name| !name.is_empty())
        .unwrap_or_default();
    let title_says_less = title.chars().count() > 2 && name.to_lowercase().contains(&title.to_lowercase());
    if title_says_less { title } else { name }
}

fn clean(name: &str) -> String {
    let name: String = name
        .replace("(TM)", "")
        .replace("(R)", "")
        .chars()
        .filter(|c| !matches!(c, '™' | '®' | '©' | '\u{200b}'..='\u{200f}' | '\u{feff}'))
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn steam_game(path: &str) -> Option<String> {
    const COMMON: &str = "\\steamapps\\common\\";
    let at = path.to_ascii_lowercase().find(COMMON)?;
    let folder = path[at + COMMON.len()..].split('\\').next().filter(|folder| !folder.is_empty())?;
    let installed = std::fs::read_dir(Path::new(&path[..at]).join("steamapps"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|file| file.file_name().to_string_lossy().starts_with("appmanifest_"))
        .filter_map(|file| std::fs::read_to_string(file.path()).ok())
        .find_map(|manifest| manifest_name(&manifest, folder));
    Some(installed.unwrap_or_else(|| folder.to_owned()))
}

fn manifest_name(manifest: &str, folder: &str) -> Option<String> {
    let value = |key: &str| {
        manifest.lines().find_map(|line| {
            let mut parts = line.trim().splitn(3, '"').skip(1);
            let found = parts.next()?;
            let value = parts.next()?.trim().strip_prefix('"')?.strip_suffix('"')?;
            found.eq_ignore_ascii_case(key).then(|| value.replace("\\\"", "\"").replace("\\\\", "\\"))
        })
    };
    value("installdir")?.eq_ignore_ascii_case(folder).then(|| value("name"))?
}

#[cfg(windows)]
fn version(path: &str) -> Version {
    use windows::core::HSTRING;
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};

    let path = HSTRING::from(path);
    let mut info = vec![0u8; unsafe { GetFileVersionInfoSizeW(&path, None) } as usize];
    if info.is_empty()
        || unsafe { GetFileVersionInfoW(&path, None, info.len() as u32, info.as_mut_ptr().cast()) }.is_err()
    {
        return Version::default();
    }
    let query = |key: String| {
        let (mut value, mut len) = (std::ptr::null_mut(), 0u32);
        unsafe { VerQueryValueW(info.as_ptr().cast(), &HSTRING::from(key), &mut value, &mut len) }
            .as_bool()
            .then_some((value.cast::<u16>(), len as usize))
            .filter(|(value, len)| !value.is_null() && *len > 0)
    };
    let mut languages = Vec::new();
    if let Some((value, bytes)) = query("\\VarFileInfo\\Translation".into()) {
        let words = unsafe { std::slice::from_raw_parts(value, bytes / 2) };
        languages.extend(words.chunks_exact(2).map(|pair| format!("{:04x}{:04x}", pair[0], pair[1])));
    }
    languages.extend(["040904b0", "040904e4", "000004b0"].map(String::from));
    let text = |name: &str| {
        languages
            .iter()
            .filter_map(|language| query(format!("\\StringFileInfo\\{language}\\{name}")))
            .map(|(value, len)| {
                let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(value, len) });
                text.split('\0').next().unwrap_or_default().trim().to_owned()
            })
            .find(|text| !text.is_empty())
            .unwrap_or_default()
    };
    Version { description: text("FileDescription"), product: text("ProductName") }
}

#[cfg(not(windows))]
fn version(_path: &str) -> Version {
    Version::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(title: &str, process: &str, description: &str, product: &str) -> String {
        let window = WindowInfo {
            hwnd: 1,
            title: title.into(),
            process: process.into(),
            path: format!("C:\\Apps\\{process}"),
            pid: 1,
        };
        pick(&window, Version { description: description.into(), product: product.into() })
    }

    #[test]
    fn names_apps_without_their_window_title() {
        assert_eq!(name("Inbox - me@x.com - Google Chrome", "chrome.exe", "Google Chrome", ""), "Google Chrome");
        assert_eq!(name("Secret plan - Word", "WINWORD.EXE", "Microsoft Word", ""), "Microsoft Word");
        assert_eq!(name("Minecraft Wiki - Firefox", "firefox.exe", "Firefox", ""), "Firefox");
        assert_eq!(name("Secret plan", "tool.exe", "", ""), "tool");
        assert_eq!(name("Secret plan", "", "", ""), "");
    }

    #[test]
    fn names_games() {
        assert_eq!(name("Overwatch", "Overwatch.exe", "Overwatch Application", ""), "Overwatch");
        assert_eq!(name("ELDEN RING™", "eldenring.exe", "ELDEN RING™", ""), "ELDEN RING");
        assert_eq!(name("Hades", "Hades.exe", " ", "Hades"), "Hades");
        assert_eq!(name("Minecraft 1.21 - Multiplayer", "javaw.exe", "OpenJDK Platform binary", ""), "Minecraft");
        assert_eq!(name("League of Legends (TM) Client", "League of Legends.exe", "", ""), "League of Legends");
    }

    #[test]
    fn reads_the_name_steam_shows() {
        let manifest = "\"AppState\"\n{\n\t\"appid\"\t\t\"730\"\n\t\"name\"\t\t\"Counter-Strike 2\"\n\t\"installdir\"\t\t\"Counter-Strike Global Offensive\"\n}\n";
        let found = |folder| manifest_name(manifest, folder);
        assert_eq!(found("counter-strike global offensive").as_deref(), Some("Counter-Strike 2"));
        assert_eq!(found("Hades"), None);
        let game = steam_game("D:\\SteamLibrary\\steamapps\\common\\Hades\\x64\\Hades.exe");
        assert_eq!(game.as_deref(), Some("Hades"));
        assert_eq!(steam_game("C:\\Games\\Hades.exe"), None);
    }
}
