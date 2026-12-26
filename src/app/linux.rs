use std::sync::mpsc::{self, Receiver};

use eframe::egui::{ComboBox, Context, RichText, Ui};

use super::{color, strong};
use crate::colors::*;
use crate::platform::{self, Share, Sound};

pub const WINDOW: [f32; 2] = [520.0, 380.0];
pub const CONNECTING: &str = "Pick a window or a screen in your desktop's dialog…";

pub struct Picker {
    context: Context,
    sound: Sound,
    players: Vec<String>,
    listed: Option<Receiver<Vec<String>>>,
}

impl Picker {
    pub fn new(context: &Context) -> Self {
        let mut picker = Self { context: context.clone(), sound: Sound::AllButDiscord, players: vec![], listed: None };
        picker.refresh();
        picker
    }

    pub fn refresh(&mut self) {
        let (tx, listed) = mpsc::channel();
        let context = self.context.clone();
        std::thread::spawn(move || {
            let players = platform::players().inspect_err(|e| crate::log_warn!("could not list the apps' sound: {e}"));
            let _ = tx.send(players.unwrap_or_default());
            context.request_repaint();
        });
        self.listed = Some(listed);
    }

    pub fn receive(&mut self) {
        if let Some(players) = self.listed.as_ref().and_then(|listed| listed.try_recv().ok()) {
            self.players = players;
            self.listed = None;
        }
    }

    pub fn selected(&self) -> Result<Share, &'static str> {
        Ok(Share { sound: self.sound.clone() })
    }

    pub fn sound(&self) -> String {
        match &self.sound {
            Sound::App(name) => format!("With the sound of {name}"),
            _ => "With the computer's sound, except the Discord app".into(),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, enabled: bool) {
        ui.label("Your desktop asks which window or screen to share when you start.");
        ui.add_space(12.0);
        ui.label(strong("Sound", TEXT));
        ui.add_enabled_ui(enabled, |ui| {
            ComboBox::from_id_salt("sound").width(ui.available_width()).selected_text(label(&self.sound)).show_ui(
                ui,
                |ui| {
                    let mut sounds = vec![Sound::AllButDiscord, Sound::Off];
                    sounds.extend(self.players.iter().cloned().map(Sound::App));
                    if !sounds.contains(&self.sound) {
                        sounds.push(self.sound.clone());
                    }
                    for sound in sounds {
                        let name = label(&sound);
                        ui.selectable_value(&mut self.sound, sound, name);
                    }
                },
            );
        });
        let hint = "An app shows up here once it plays something. Discord in a browser isn't left out.";
        ui.label(RichText::new(hint).size(12.0).color(color(MUTED)));
    }
}

fn label(sound: &Sound) -> String {
    match sound {
        Sound::AllButDiscord => "Every app except Discord".into(),
        Sound::App(name) => format!("Only {name}"),
        Sound::Off => "No sound".into(),
    }
}
