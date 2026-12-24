use std::time::Duration;

use crate::image::I420;
use crate::video::VideoSource;
use crate::window::WindowInfo;
use crate::BoxErr;

const CLIENT: &str = "LeagueClientUx.exe";
const GAME: &str = "League of Legends.exe";
const CHECK_EVERY: Duration = Duration::from_secs(1);
const MAX_WAIT: Duration = Duration::from_secs(60);

pub fn is_league(window: &WindowInfo) -> bool {
    is_client(window) || is_game(window)
}

fn is_client(window: &WindowInfo) -> bool {
    window.process.eq_ignore_ascii_case(CLIENT)
}

fn is_game(window: &WindowInfo) -> bool {
    window.process.eq_ignore_ascii_case(GAME)
}

type List = Box<dyn FnMut() -> Vec<WindowInfo> + Send>;
type Open = Box<dyn FnMut(&WindowInfo) -> Result<Box<dyn VideoSource>, BoxErr> + Send>;
type Switched = Box<dyn FnMut(&WindowInfo) + Send>;

pub struct LeagueCapture {
    list: List,
    open: Open,
    switched: Switched,
    source: Option<Box<dyn VideoSource>>,
    current: isize,
    client: Option<isize>,
    refused: Option<isize>,
    next_check: Duration,
    lost_at: Option<Duration>,
}

impl LeagueCapture {
    pub fn start(window: &WindowInfo, list: List, mut open: Open, switched: Switched) -> Result<Self, BoxErr> {
        Ok(Self {
            source: Some(open(window)?),
            list,
            open,
            switched,
            current: window.hwnd,
            client: is_client(window).then_some(window.hwnd),
            refused: None,
            next_check: Duration::ZERO,
            lost_at: None,
        })
    }

    fn follow(&mut self) {
        let windows = (self.list)();
        let game = windows.iter().find(|w| is_game(w));
        let next = if self.source.is_some() {
            game.filter(|w| w.hwnd != self.current)
        } else {
            game.or_else(|| windows.iter().find(|w| is_client(w) && Some(w.hwnd) == self.client))
                .or_else(|| windows.iter().find(|w| is_client(w)))
        };
        let Some(window) = next else { return };

        match (self.open)(window) {
            Ok(source) => {
                crate::log_info!("now sharing {} ({})", window.title, window.process);
                self.source = Some(source);
                self.current = window.hwnd;
                if is_client(window) {
                    self.client = Some(window.hwnd);
                }
                self.refused = None;
                self.lost_at = None;
                (self.switched)(window);
            }
            Err(e) if self.refused != Some(window.hwnd) => {
                self.refused = Some(window.hwnd);
                crate::log_warn!("could not switch to {}: {e}", window.process);
            }
            Err(_) => {}
        }
    }
}

impl VideoSource for LeagueCapture {
    fn update(&mut self, image: &mut Option<I420>, elapsed: Duration) -> bool {
        if self.source.as_mut().is_some_and(|source| !source.update(image, elapsed)) {
            self.source = None;
            self.lost_at = Some(elapsed);
            self.next_check = elapsed;
        }
        if elapsed >= self.next_check {
            self.next_check = elapsed + CHECK_EVERY;
            self.follow();
        }
        self.lost_at.is_none_or(|at| elapsed - at < MAX_WAIT)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct Desktop {
        windows: Vec<WindowInfo>,
        refuse: Option<isize>,
        switches: Vec<isize>,
    }

    struct Fake(Arc<Mutex<Desktop>>, isize);

    impl VideoSource for Fake {
        fn update(&mut self, _: &mut Option<I420>, _: Duration) -> bool {
            self.0.lock().unwrap().windows.iter().any(|w| w.hwnd == self.1)
        }
    }

    fn window(hwnd: isize, process: &str) -> WindowInfo {
        WindowInfo { hwnd, title: "League of Legends".into(), process: process.into(), path: String::new(), pid: hwnd as u32 }
    }

    fn start(windows: Vec<WindowInfo>) -> (Arc<Mutex<Desktop>>, LeagueCapture) {
        let shared = windows[0].clone();
        let desktop = Arc::new(Mutex::new(Desktop { windows, ..Default::default() }));
        let (listed, opened, switched) = (desktop.clone(), desktop.clone(), desktop.clone());
        let capture = LeagueCapture::start(
            &shared,
            Box::new(move || listed.lock().unwrap().windows.clone()),
            Box::new(move |w| {
                if opened.lock().unwrap().refuse == Some(w.hwnd) {
                    return Err("refused".into());
                }
                Ok(Box::new(Fake(opened.clone(), w.hwnd)))
            }),
            Box::new(move |w| switched.lock().unwrap().switches.push(w.hwnd)),
        );
        (desktop, capture.unwrap())
    }

    fn tick(capture: &mut LeagueCapture, secs: u64) -> bool {
        capture.update(&mut None, Duration::from_secs(secs))
    }

    #[test]
    fn follows_the_game_and_returns_to_the_same_client() {
        let (desktop, mut capture) = start(vec![window(1, CLIENT)]);
        assert!(tick(&mut capture, 0));
        desktop.lock().unwrap().windows = vec![window(9, CLIENT), window(2, GAME), window(1, CLIENT)];
        assert!(tick(&mut capture, 1));
        assert!(tick(&mut capture, 2));
        desktop.lock().unwrap().windows.remove(1);
        assert!(tick(&mut capture, 3));
        assert_eq!(desktop.lock().unwrap().switches, [2, 1]);
    }

    #[test]
    fn waits_for_a_client_that_closes_during_the_game() {
        let (desktop, mut capture) = start(vec![window(1, CLIENT)]);
        let mut at = |secs, windows| {
            desktop.lock().unwrap().windows = windows;
            tick(&mut capture, secs)
        };
        assert!(at(1, vec![]));
        assert!(at(30, vec![window(2, GAME)]));
        assert!(at(2000, vec![]));
        assert!(at(2030, vec![window(3, CLIENT)]));
        assert_eq!(desktop.lock().unwrap().switches, [2, 3]);
    }

    #[test]
    fn ends_when_league_stays_closed() {
        let (desktop, mut capture) = start(vec![window(1, CLIENT)]);
        desktop.lock().unwrap().windows = vec![window(7, "chrome.exe")];
        assert!(tick(&mut capture, 10));
        assert!(tick(&mut capture, 69));
        assert!(!tick(&mut capture, 70));
        assert!(desktop.lock().unwrap().switches.is_empty());
    }

    #[test]
    fn keeps_the_client_until_the_game_can_be_captured() {
        let (desktop, mut capture) = start(vec![window(1, CLIENT), window(2, GAME)]);
        desktop.lock().unwrap().refuse = Some(2);
        assert!(tick(&mut capture, 0));
        assert!(desktop.lock().unwrap().switches.is_empty());
        desktop.lock().unwrap().refuse = None;
        assert!(tick(&mut capture, 1));
        assert_eq!(desktop.lock().unwrap().switches, [2]);
    }
}
