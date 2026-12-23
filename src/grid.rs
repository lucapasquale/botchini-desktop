#[cfg(windows)]
use windows::Win32::Foundation::RECT;

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Default)]
pub struct Grid {
    pub width: i32,
    pub height: i32,
    count: usize,
    scroll: i32,
    gap: i32,
    padding: i32,
    label: i32,
    bar: i32,
}

impl Grid {
    pub const COLUMNS: usize = 2;

    pub fn resize(&mut self, width: i32, height: i32, px: fn(i32) -> i32) {
        (self.width, self.height) = (width, height);
        (self.gap, self.padding, self.label, self.bar) = (px(10), px(6), px(26), px(6));
        self.scroll_by(0);
    }

    pub fn set_count(&mut self, count: usize) {
        self.count = count;
        self.scroll_by(0);
    }

    pub fn scroll_by(&mut self, delta: i32) {
        self.scroll = (self.scroll + delta).clamp(0, self.max_scroll());
    }

    pub fn reveal(&mut self, index: usize) {
        let tile = self.tile(index);
        self.scroll_by((tile.bottom - self.height).max(0));
        self.scroll_by(self.tile(index).top.min(0));
    }

    pub fn tile(&self, index: usize) -> RECT {
        let (column, row) = ((index % Self::COLUMNS) as i32, (index / Self::COLUMNS) as i32);
        let left = column * (self.tile_width() + self.gap);
        let top = row * (self.tile_height() + self.gap) - self.scroll;
        RECT { left, top, right: left + self.tile_width(), bottom: top + self.tile_height() }
    }

    pub fn preview(&self, index: usize) -> RECT {
        let tile = self.tile(index);
        RECT {
            left: tile.left + self.padding,
            top: tile.top + self.padding,
            right: tile.right - self.padding,
            bottom: tile.bottom - self.label,
        }
    }

    pub fn label(&self, index: usize) -> RECT {
        let preview = self.preview(index);
        RECT { top: preview.bottom, bottom: preview.bottom + self.label, ..preview }
    }

    pub fn hit(&self, x: i32, y: i32) -> Option<usize> {
        (0..self.count).find(|&index| {
            let tile = self.tile(index);
            (tile.left..tile.right).contains(&x) && (tile.top..tile.bottom).contains(&y)
        })
    }

    pub fn place(&self, index: usize, width: i32, height: i32) -> Option<(RECT, RECT)> {
        let area = self.preview(index);
        let (area_width, area_height) = (area.right - area.left, area.bottom - area.top);
        let scale = (area_width as f32 / width as f32).min(area_height as f32 / height as f32).min(1.0);
        let shown_width = ((width as f32 * scale) as i32).max(1);
        let shown_height = ((height as f32 * scale) as i32).max(1);
        let left = area.left + (area_width - shown_width) / 2;
        let top = area.top + (area_height - shown_height) / 2;
        let (visible_top, visible_bottom) = (top.max(0), (top + shown_height).min(self.height));
        if visible_top >= visible_bottom {
            return None;
        }
        let source = |y: i32| (y - top) * height / shown_height;
        Some((
            RECT { left, top: visible_top, right: left + shown_width, bottom: visible_bottom },
            RECT { left: 0, top: source(visible_top), right: width, bottom: source(visible_bottom) },
        ))
    }

    pub fn scrollbar(&self) -> Option<RECT> {
        let max = self.max_scroll();
        if max == 0 {
            return None;
        }
        let top = self.scroll * (self.height - self.bar_height()) / max;
        Some(RECT { left: self.width - self.bar, top, right: self.width, bottom: top + self.bar_height() })
    }

    pub fn drag(&mut self, top: i32) {
        self.scroll = top * self.max_scroll() / (self.height - self.bar_height()).max(1);
        self.scroll_by(0);
    }

    fn bar_height(&self) -> i32 {
        self.height * self.height / self.content_height().max(1)
    }

    fn tile_width(&self) -> i32 {
        (self.width - self.bar - self.gap * Self::COLUMNS as i32) / Self::COLUMNS as i32
    }

    fn tile_height(&self) -> i32 {
        (self.tile_width() - 2 * self.padding) * 9 / 16 + self.padding + self.label
    }

    fn content_height(&self) -> i32 {
        let rows = self.count.div_ceil(Self::COLUMNS) as i32;
        (rows * (self.tile_height() + self.gap) - self.gap).max(0)
    }

    fn max_scroll(&self) -> i32 {
        (self.content_height() - self.height).max(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid(count: usize) -> Grid {
        let mut grid = Grid::default();
        grid.resize(488, 336, |v| v);
        grid.set_count(count);
        grid
    }

    #[test]
    fn previews_keep_their_aspect_ratio() {
        let (to, from) = grid(1).place(0, 1920, 1080).unwrap();
        assert_eq!(from, RECT { left: 0, top: 0, right: 1920, bottom: 1080 });
        let ratio = (to.right - to.left) as f32 / (to.bottom - to.top) as f32;
        assert!((ratio - 16.0 / 9.0).abs() < 0.03, "{ratio}");
        let (small, _) = grid(1).place(0, 40, 30).unwrap();
        assert_eq!((small.right - small.left, small.bottom - small.top), (40, 30));
    }

    #[test]
    fn previews_are_cropped_at_the_edges() {
        let mut grid = grid(20);
        grid.scroll_by(60);
        let (to, from) = grid.place(0, 1920, 1080).unwrap();
        assert_eq!(to.top, 0);
        assert!(from.top > 0 && from.bottom == 1080);
        assert_eq!(grid.place(19, 1920, 1080), None);
    }

    #[test]
    fn scrolling_stays_in_range() {
        let mut grid = grid(20);
        grid.scroll_by(-50);
        assert_eq!(grid.tile(0).top, 0);
        grid.scroll_by(100_000);
        assert_eq!(grid.tile(19).bottom, grid.height);
        assert_eq!(grid.scrollbar().unwrap().bottom, grid.height);
        grid.set_count(2);
        assert_eq!(grid.tile(0).top, 0);
        assert_eq!(grid.scrollbar(), None);
    }

    #[test]
    fn reveals_and_hits_tiles() {
        let mut grid = grid(20);
        grid.reveal(11);
        let tile = grid.tile(11);
        assert!(tile.top >= 0 && tile.bottom <= grid.height);
        assert_eq!(grid.hit(tile.left + 5, tile.top + 5), Some(11));
        grid.reveal(0);
        assert_eq!(grid.tile(0).top, 0);
        assert_eq!(grid.hit(grid.width - 1, 5), None);
    }
}
