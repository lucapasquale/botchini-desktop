use std::sync::mpsc::{self, Receiver};

use eframe::egui::{
    Align2, ColorImage, Context, FontId, Rect, ScrollArea, Sense, Stroke, StrokeKind, TextureHandle, TextureOptions,
    Ui, Vec2,
};

use super::{choice, color};
use crate::colors::*;
use crate::platform::{self, Kind, Share};

pub const WINDOW: [f32; 2] = [520.0, 640.0];
pub const CONNECTING: &str = "Connecting…";
const TABS: [(Kind, &str); 2] = [(Kind::Window, "Applications"), (Kind::Screen, "Screens")];
const LIST_HEIGHT: f32 = 336.0;
const GAP: f32 = 10.0;
const PADDING: f32 = 6.0;
const LABEL: f32 = 26.0;
const PREVIEW: (usize, usize) = (464, 261);

enum Found {
    List(Result<Vec<Share>, String>),
    Preview((Kind, u32), ColorImage),
}

struct Item {
    share: Share,
    preview: Option<TextureHandle>,
}

pub struct Picker {
    context: Context,
    tab: Kind,
    items: Vec<Item>,
    selected: Option<(Kind, u32)>,
    error: Option<String>,
    found: Option<Receiver<Found>>,
}

impl Picker {
    pub fn new(context: &Context) -> Self {
        let mut picker = Self {
            context: context.clone(),
            tab: Kind::Window,
            items: vec![],
            selected: None,
            error: None,
            found: None,
        };
        picker.refresh();
        picker
    }

    pub fn refresh(&mut self) {
        let (tx, found) = mpsc::channel();
        let context = self.context.clone();
        std::thread::spawn(move || {
            let shares = platform::list().map_err(|e| e.to_string());
            let previewed = shares.clone().unwrap_or_default();
            if tx.send(Found::List(shares)).is_err() {
                return;
            }
            context.request_repaint();
            for share in previewed {
                let Some(preview) = platform::preview(&share, PREVIEW.0, PREVIEW.1) else { continue };
                let image = ColorImage::from_rgba_unmultiplied([preview.width, preview.height], &preview.rgba);
                if tx.send(Found::Preview((share.kind, share.id), image)).is_err() {
                    return;
                }
                context.request_repaint();
            }
        });
        self.found = Some(found);
    }

    pub fn receive(&mut self) {
        let Some(found) = &self.found else { return };
        while let Ok(found) = found.try_recv() {
            match found {
                Found::List(Ok(shares)) => {
                    self.error = None;
                    self.items = shares.into_iter().map(|share| Item { share, preview: None }).collect();
                }
                Found::List(Err(e)) => {
                    crate::log_warn!("could not list the windows: {e}");
                    self.items.clear();
                    self.error = Some(e);
                }
                Found::Preview(key, image) => {
                    let texture = self.context.load_texture(format!("preview-{key:?}"), image, TextureOptions::LINEAR);
                    if let Some(item) = self.items.iter_mut().find(|item| (item.share.kind, item.share.id) == key) {
                        item.preview = Some(texture);
                    }
                }
            }
        }
    }

    pub fn selected(&self) -> Result<Share, &'static str> {
        self.items
            .iter()
            .map(|item| &item.share)
            .find(|share| share.kind == self.tab && Some((share.kind, share.id)) == self.selected)
            .cloned()
            .ok_or(match self.tab {
                Kind::Window => "Pick a window first.",
                Kind::Screen => "Pick a screen first.",
            })
    }

    pub fn sound(&self) -> String {
        match self.tab {
            Kind::Window => "With the app's audio".into(),
            Kind::Screen => "With the computer's sound, except the Discord app".into(),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, enabled: bool) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let size = Vec2::new((ui.available_width() - 4.0) / 2.0, 34.0);
            for (tab, label) in TABS {
                if choice(ui, enabled, self.tab == tab, label, size) {
                    self.tab = tab;
                }
            }
        });
        ui.add_space(10.0);
        ui.allocate_ui(Vec2::new(ui.available_width(), LIST_HEIGHT), |ui| {
            ui.set_min_height(LIST_HEIGHT);
            if let Some(error) = &self.error {
                ui.label(error);
                return;
            }
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| self.grid(ui, enabled));
        });
    }

    fn grid(&mut self, ui: &mut Ui, enabled: bool) {
        let shown: Vec<&Item> = self.items.iter().filter(|item| item.share.kind == self.tab).collect();
        if shown.is_empty() {
            ui.label(if self.items.is_empty() { "Looking for windows and screens…" } else { "Nothing to share" });
            return;
        }
        let width = (ui.available_width() - 2.0 * GAP) / 2.0;
        let height = (width - 2.0 * PADDING) * 9.0 / 16.0 + PADDING + LABEL;
        let mut picked = None;
        for row in shown.chunks(2) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                for item in row {
                    let key = (item.share.kind, item.share.id);
                    if tile(ui, item, enabled, self.selected == Some(key), Vec2::new(width, height)) {
                        picked = Some(key);
                    }
                }
            });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }
        self.selected = picked.or(self.selected);
    }
}

fn tile(ui: &mut Ui, item: &Item, enabled: bool, selected: bool, size: Vec2) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, response) = ui.allocate_exact_size(size, sense);
    let painter = ui.painter();
    let fill = if selected || (enabled && response.hovered()) { CARD_HOVER } else { CARD };
    painter.rect_filled(rect, 8.0, color(fill));
    if selected {
        painter.rect_stroke(rect, 8.0, Stroke::new(2.0, color(RING)), StrokeKind::Inside);
    }
    let area = Rect::from_min_max(rect.min + Vec2::splat(PADDING), rect.max - Vec2::new(PADDING, LABEL));
    painter.rect_filled(area, 0.0, color(THUMBNAIL));
    if let Some(preview) = &item.preview {
        let scale = (area.size() / preview.resolution_vec2()).min_elem();
        let placed = Rect::from_center_size(area.center(), preview.resolution_vec2() * scale);
        let whole = Rect::from_min_max(Default::default(), eframe::egui::pos2(1.0, 1.0));
        painter.image(preview.id(), placed, whole, color(if enabled || selected { WHITE } else { DISABLED }));
    }
    let name = match item.share.kind {
        Kind::Window => format!("{} · {}", item.share.app, item.share.name),
        Kind::Screen => item.share.name.clone(),
    };
    let label = Rect::from_min_max(eframe::egui::pos2(area.left(), area.bottom()), eframe::egui::pos2(area.right(), rect.bottom()));
    painter.with_clip_rect(label).text(
        label.left_center(),
        Align2::LEFT_CENTER,
        name,
        FontId::proportional(13.0),
        color(if enabled || selected { TEXT } else { DISABLED }),
    );
    response.clicked()
}
