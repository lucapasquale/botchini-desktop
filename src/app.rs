use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Button, Color32, Context, FontId, Layout, RichText, Stroke, Ui, Vec2};

use crate::colors::*;
use crate::login::{self, Login};
use crate::quality::{Quality, Resolution, FRAME_RATES};
use crate::session::{self, Config, Session, Source};
use crate::update::{self, Update};
use crate::whip::KEY_REFUSED;
use crate::BoxErr;

#[cfg(target_os = "linux")]
#[path = "app/linux.rs"]
mod picker;
#[cfg(target_os = "macos")]
#[path = "app/macos.rs"]
mod picker;

use picker::Picker;

const NAME_RETRY: Duration = Duration::from_secs(30);
const RESOLUTIONS: [(Resolution, &str); 3] =
    [(Resolution::P720, "720p"), (Resolution::P1080, "1080p"), (Resolution::Source, "Source")];

pub struct Options {
    pub key: Option<String>,
    pub whip_url: String,
    pub update_url: String,
    pub quality: Quality,
    pub config: Box<dyn Fn(String, Quality) -> Config>,
}

enum Event {
    LoggedIn(Result<Login, String>),
    UserName { key: String, name: String },
    Ended(Result<&'static str, String>),
    Updated(Update),
    UpdateBlocked(String),
}

#[derive(Clone)]
struct Events {
    sender: Sender<Event>,
    context: Context,
}

impl Events {
    fn send(&self, event: Event) {
        let _ = self.sender.send(event);
        self.context.request_repaint();
    }
}

struct Running {
    session: Arc<Session>,
    thread: JoinHandle<()>,
    title: String,
    live_since: Option<Instant>,
    counted: Option<(Instant, u64)>,
    fps: Option<f64>,
}

struct Status {
    text: String,
    error: bool,
}

struct App {
    key: Option<String>,
    whip_url: String,
    quality: Quality,
    config: Box<dyn Fn(String, Quality) -> Config>,
    events: Events,
    received: Receiver<Event>,
    picker: Picker,
    user: String,
    status: Status,
    logging_in: Option<Arc<AtomicBool>>,
    running: Option<Running>,
    update: Option<Update>,
}

pub fn run(options: Options) -> Result<(), BoxErr> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/idle.png"))?;
    let viewport = egui::ViewportBuilder::default()
        .with_app_id("botchini-desktop")
        .with_inner_size(picker::WINDOW)
        .with_min_inner_size(picker::WINDOW)
        .with_icon(icon);
    let native = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("Botchini Desktop", native, Box::new(|cc| Ok(Box::new(App::new(options, &cc.egui_ctx)))))
        .map_err(|e| format!("could not open the window: {e}").into())
}

fn color(rgb: u32) -> Color32 {
    Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8)
}

fn strong(text: impl Into<String>, rgb: u32) -> RichText {
    RichText::new(text).size(14.0).strong().color(color(rgb))
}

fn button(text: &str, fill: u32) -> Button<'_> {
    Button::new(strong(text, WHITE)).fill(color(fill)).corner_radius(6)
}

fn choice(ui: &mut Ui, enabled: bool, selected: bool, label: &str, size: Vec2) -> bool {
    let (fill, text) = if selected { (CARD_HOVER, WHITE) } else { (CARD, MUTED) };
    let stroke = if selected { Stroke::new(2.0, color(RING)) } else { Stroke::NONE };
    let button = Button::new(strong(label, text)).fill(color(fill)).stroke(stroke).corner_radius(6).min_size(size);
    ui.add_enabled(enabled, button).clicked()
}

fn style(context: &Context) {
    context.set_theme(egui::Theme::Dark);
    context.all_styles_mut(|style| {
        style.visuals.panel_fill = color(BACKGROUND);
        style.visuals.window_fill = color(CARD);
        style.visuals.override_text_color = Some(color(TEXT));
        style.interaction.selectable_labels = false;
        style.text_styles.insert(egui::TextStyle::Body, FontId::proportional(14.0));
        style.text_styles.insert(egui::TextStyle::Button, FontId::proportional(14.0));
    });
}

impl App {
    fn new(options: Options, context: &Context) -> Self {
        style(context);
        let (sender, received) = mpsc::channel();
        let events = Events { sender, context: context.clone() };
        watch_updates(options.update_url, events.clone());
        let mut app = Self {
            key: options.key.map(|key| key.trim().to_owned()).filter(|key| !key.is_empty()),
            whip_url: options.whip_url,
            quality: options.quality,
            config: options.config,
            events,
            received,
            picker: Picker::new(context),
            user: String::new(),
            status: Status { text: String::new(), error: false },
            logging_in: None,
            running: None,
            update: None,
        };
        if app.key.is_some() {
            app.picker.refresh();
        }
        app.fetch_user_name();
        app
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.status = Status { text: text.into(), error: false };
    }

    fn set_error(&mut self, text: impl Into<String>) {
        self.status = Status { text: text.into(), error: true };
    }

    fn fetch_user_name(&self) {
        let Some(key) = self.key.clone() else { return };
        let (whip_url, events) = (self.whip_url.clone(), self.events.clone());
        std::thread::spawn(move || {
            for _ in 0..10 {
                match login::user_name(&whip_url, &key) {
                    Ok(name) => return events.send(Event::UserName { key, name }),
                    Err(ureq::Error::StatusCode(status)) => {
                        return crate::log_warn!("could not get the user name: the server answered {status}");
                    }
                    Err(e) => crate::log_warn!("could not get the user name: {e}"),
                }
                std::thread::sleep(NAME_RETRY);
            }
        });
    }

    fn log_in(&mut self) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (canceled, whip_url, events) = (cancel.clone(), self.whip_url.clone(), self.events.clone());
        std::thread::spawn(move || {
            let run = || login::run(&whip_url, &canceled, open_browser).map_err(|e| e.to_string());
            events.send(Event::LoggedIn(guarded(run)));
        });
        self.logging_in = Some(cancel);
        self.set_status("Finish logging in on your browser…");
    }

    fn log_out(&mut self) {
        self.key = None;
        self.user.clear();
        crate::telemetry::set_key(None);
        self.set_status("");
        if let Err(e) = crate::delete_key() {
            crate::log_warn!("could not delete the stream key: {e}");
            self.set_error("Could not delete the saved login, so it comes back when the app reopens.");
        }
    }

    fn start(&mut self) {
        let Some(key) = self.key.clone() else { return };
        let share = match self.picker.selected() {
            Ok(share) => share,
            Err(e) => return self.set_error(e),
        };
        let session = Arc::new(Session::default());
        let config = (self.config)(key, self.quality);
        let title = share.title();
        let (events, running) = (self.events.clone(), session.clone());
        let thread = std::thread::spawn(move || {
            let run = || session::run(config, Source::Share(share), &running).map_err(|e| e.to_string());
            events.send(Event::Ended(guarded(run)));
        });
        self.running = Some(Running { session, thread, title, live_since: None, counted: None, fps: None });
        self.set_status(picker::CONNECTING);
    }

    fn stop(&mut self) {
        if let Some(running) = &self.running {
            running.session.stop.store(true, Ordering::Relaxed);
            self.set_status("Stopping…");
        }
    }

    fn receive(&mut self) {
        while let Ok(event) = self.received.try_recv() {
            match event {
                Event::LoggedIn(result) => self.logged_in(result),
                Event::UserName { key, name } if self.key.as_deref() == Some(key.as_str()) => self.user = name,
                Event::UserName { .. } => {}
                Event::Ended(result) => self.ended(result),
                Event::Updated(update) => self.update = Some(update),
                Event::UpdateBlocked(reason) if self.running.is_none() => self.set_error(reason),
                Event::UpdateBlocked(_) => {}
            }
        }
    }

    fn logged_in(&mut self, result: Result<Login, String>) {
        self.logging_in = None;
        match result {
            Ok(login) => {
                if let Err(e) = crate::save_key(&login.stream_key) {
                    crate::log_warn!("could not save the stream key: {e}");
                }
                crate::telemetry::set_key(Some(&login.stream_key));
                self.key = Some(login.stream_key);
                self.picker.refresh();
                self.set_status(format!("Logged in as {} on {}.", login.user, login.server));
                self.user = login.user;
                self.events.context.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            Err(e) => {
                crate::log_warn!("login failed: {e}");
                self.set_error(format!("Login failed: {e}."));
            }
        }
    }

    fn ended(&mut self, result: Result<&'static str, String>) {
        if let Some(running) = self.running.take() {
            let _ = running.thread.join();
        }
        self.picker.refresh();
        match result {
            Ok(reason) => self.set_status(format!("Stream ended: {reason}.")),
            Err(e) if e == session::CANCELED => self.set_status("Stream ended: stopped."),
            Err(e) => {
                crate::log_error!("stream failed: {e}");
                if e == KEY_REFUSED {
                    self.log_out();
                }
                self.set_error(format!("Stream failed: {e}"));
            }
        }
    }

    fn show_progress(&mut self) {
        let Some(running) = &mut self.running else { return };
        self.events.context.request_repaint_after(Duration::from_secs(1));
        let stats = &running.session.stats;
        if running.session.stop.load(Ordering::Relaxed) {
            return;
        }
        if !stats.connected.load(Ordering::Relaxed) {
            running.counted = None;
            if running.live_since.is_some() {
                self.set_status("Connection lost, reconnecting…");
            }
            return;
        }
        let live = running.live_since.get_or_insert_with(Instant::now).elapsed().as_secs();
        let frames = stats.video_frames.load(Ordering::Relaxed);
        let (at, before) = *running.counted.get_or_insert((Instant::now(), frames));
        if at.elapsed() >= Duration::from_millis(900) {
            running.fps = Some((frames - before) as f64 / at.elapsed().as_secs_f64());
            running.counted = Some((Instant::now(), frames));
        }
        let audio = match &*running.session.audio.lock().unwrap() {
            None => "Audio is starting".to_owned(),
            Some(Ok(())) => self.picker.sound(),
            Some(Err(e)) => format!("NO AUDIO: {e}"),
        };
        let text = format!(
            "LIVE {:02}:{:02}, {}x{}{}: {}\n{audio}",
            live / 60,
            live % 60,
            stats.width.load(Ordering::Relaxed),
            stats.height.load(Ordering::Relaxed),
            running.fps.map_or(String::new(), |fps| format!(" at {fps:.0} fps")),
            running.title,
        );
        self.set_status(text);
    }

    fn login_view(&mut self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space((ui.available_height() / 2.0 - 60.0).max(0.0));
            let (label, fill) =
                if self.logging_in.is_some() { ("Cancel", CARD_HOVER) } else { ("Log in with Discord", PRIMARY) };
            if ui.add(button(label, fill).min_size(Vec2::new(220.0, 44.0))).clicked() {
                match &self.logging_in {
                    Some(cancel) => cancel.store(true, Ordering::Relaxed),
                    None => self.log_in(),
                }
            }
            ui.add_space(12.0);
            self.status_label(ui);
        });
    }

    fn status_label(&self, ui: &mut Ui) {
        let rgb = if self.status.error { ERROR } else { MUTED };
        ui.label(RichText::new(&self.status.text).color(color(rgb)));
    }

    fn main_view(&mut self, ui: &mut Ui) {
        let idle = self.running.is_none();
        ui.horizontal(|ui| {
            ui.label(RichText::new("BOTCHINI").size(20.0).strong().color(color(BRAND)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(idle, button("Refresh", CARD_HOVER).min_size(Vec2::new(90.0, 30.0))).clicked() {
                    self.picker.refresh();
                }
            });
        });
        ui.add_space(8.0);
        self.picker.show(ui, idle);
        ui.add_space(12.0);
        self.quality_choices(ui, idle);
        ui.add_space(12.0);
        let (label, fill) = if idle { ("Start streaming", PRIMARY) } else { ("Stop streaming", DANGER) };
        if ui.add_sized([ui.available_width(), 42.0], button(label, fill)).clicked() {
            if idle { self.start() } else { self.stop() }
        }
        ui.add_space(8.0);
        self.status_label(ui);
    }

    fn quality_choices(&mut self, ui: &mut Ui, enabled: bool) {
        let mut quality = self.quality;
        let size = Vec2::new(74.0, 30.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (resolution, label) in RESOLUTIONS {
                if choice(ui, enabled, quality.resolution == resolution, label, size) {
                    quality.resolution = resolution;
                }
            }
            ui.add_space(20.0);
            for fps in FRAME_RATES {
                if choice(ui, enabled, quality.fps == fps, &format!("{fps} fps"), size) {
                    quality.fps = fps;
                }
            }
        });
        if quality != self.quality {
            self.quality = quality;
            if let Err(e) = crate::save_quality(quality) {
                crate::log_warn!("could not save the stream quality: {e}");
            }
        }
    }

    fn footer(&mut self, ui: &mut Ui) {
        let small = |text: String| RichText::new(text).size(12.0).color(color(MUTED));
        ui.horizontal(|ui| {
            if self.key.is_some() {
                if !self.user.is_empty() {
                    ui.label(small(format!("Logged in as {}", self.user)));
                }
                if self.running.is_none() && ui.add(Button::new(small("Log out".into())).frame(false)).clicked() {
                    self.log_out();
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(small(concat!("v", env!("CARGO_PKG_VERSION")).into()));
                let Some(update) = &self.update else { return };
                let label = format!("Restart to update to v{}", update.version);
                if self.running.is_none() && ui.link(RichText::new(label).size(12.0).color(color(BRAND))).clicked() {
                    match update.restart() {
                        Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(e) => crate::log_warn!("could not restart: {e}"),
                    }
                }
            });
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.receive();
        self.picker.receive();
        self.show_progress();
        let margin = egui::Frame::new().fill(color(BACKGROUND)).inner_margin(16);
        egui::Panel::bottom("footer").frame(margin.inner_margin(egui::vec2(16.0, 8.0))).show_separator_line(false).show(
            ui,
            |ui| self.footer(ui),
        );
        egui::CentralPanel::default().frame(margin).show(ui, |ui| {
            if self.key.is_some() { self.main_view(ui) } else { self.login_view(ui) }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(running) = self.running.take() {
            running.session.stop.store(true, Ordering::Relaxed);
            let _ = running.thread.join();
        }
    }
}

fn guarded<T>(run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err("internal error, see botchini-desktop.log".into()))
}

fn watch_updates(url: String, events: Events) {
    if url == "off" {
        return;
    }
    std::thread::spawn(move || loop {
        match update::install_latest(&url) {
            Ok(Some(update)) => {
                crate::log_info!("updated to {}", update.version);
                return events.send(Event::Updated(update));
            }
            Ok(None) => {}
            Err(e) => {
                crate::log_warn!("could not update: {e}");
                if e.is::<update::Blocked>() {
                    events.send(Event::UpdateBlocked(format!("Could not update: {e}.")));
                }
            }
        }
        std::thread::sleep(update::CHECK_INTERVAL);
    });
}

fn open_browser(url: &str) -> Result<(), BoxErr> {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let status = std::process::Command::new(opener).arg(url).status();
    if status.is_ok_and(|status| status.success()) { Ok(()) } else { Err("could not open the browser".into()) }
}
