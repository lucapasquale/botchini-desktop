use std::sync::atomic::AtomicBool;
#[cfg(not(windows))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(not(windows))]
use crate::image::{draw_bgra, fit, I420};
#[cfg(not(windows))]
use crate::video::VideoSource;

#[derive(Default)]
pub struct Picture {
    pub bgra: Vec<u8>,
    pub width: usize,
    pub height: usize,
    fresh: bool,
}

#[derive(Clone, Default)]
pub struct Shared {
    pub picture: Arc<Mutex<Picture>>,
    pub closed: Arc<AtomicBool>,
    #[cfg_attr(not(windows), allow(dead_code))]
    pub gap: Duration,
}

impl Shared {
    pub fn store(&self, rows: &[u8], pitch: usize, width: usize, height: usize, finish: impl FnOnce(&mut [u8])) {
        let mut picture = self.picture.lock().unwrap();
        picture.bgra.clear();
        for row in rows.chunks(pitch).take(height) {
            picture.bgra.extend_from_slice(&row[..width * 4]);
        }
        finish(&mut picture.bgra);
        (picture.width, picture.height, picture.fresh) = (width, height, true);
    }

    pub fn take(&self, picture: &mut Picture) -> bool {
        let mut newest = self.picture.lock().unwrap();
        if !newest.fresh {
            return false;
        }
        newest.fresh = false;
        std::mem::swap(&mut *newest, picture);
        true
    }
}

#[cfg(not(windows))]
pub struct Frames<C> {
    shared: Shared,
    picture: Picture,
    limit: (usize, usize),
    _capture: C,
}

#[cfg(not(windows))]
impl<C> Frames<C> {
    pub fn new(shared: Shared, limit: (usize, usize), capture: C) -> Self {
        Self { shared, picture: Picture::default(), limit, _capture: capture }
    }
}

#[cfg(not(windows))]
impl<C: Send> VideoSource for Frames<C> {
    fn update(&mut self, image: &mut Option<I420>, _elapsed: Duration) -> bool {
        if self.shared.closed.load(Ordering::Relaxed) {
            return false;
        }
        if self.shared.take(&mut self.picture) {
            let Picture { bgra, width, height, .. } = &self.picture;
            let image = image.get_or_insert_with(|| {
                let (w, h) = fit(*width, *height, self.limit.0, self.limit.1);
                I420::black(w, h)
            });
            draw_bgra(bgra, *width, *height, image);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_each_picture_once_until_the_source_closes() {
        let shared = Shared::default();
        let mut frames = Frames::new(shared.clone(), (64, 32), ());
        let mut image = None;
        assert!(frames.update(&mut image, Duration::ZERO));
        assert!(image.is_none());

        let padded = [[255u8; 40 * 4].as_slice(), &[0; 16]].concat().repeat(20);
        shared.store(&padded, 40 * 4 + 16, 40, 20, |_| {});
        assert!(frames.update(&mut image, Duration::ZERO));
        let picture = image.as_ref().unwrap();
        assert_eq!((picture.width, picture.height), (40, 20));
        assert!(picture.planes().0.iter().all(|&y| y == 235));
        assert!(!shared.take(&mut Picture::default()));

        shared.closed.store(true, Ordering::Relaxed);
        assert!(!frames.update(&mut image, Duration::ZERO));
    }
}
