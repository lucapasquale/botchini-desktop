//! Planar YUV frames, and the BGRA → I420 conversion for captured windows.

/// One I420 frame (BT.709 limited range). Both dimensions are even.
#[derive(Clone)]
pub struct I420 {
    pub width: usize,
    pub height: usize,
    /// Y plane, then U, then V, without row padding.
    pub data: Vec<u8>,
}

impl I420 {
    pub fn black(width: usize, height: usize) -> Self {
        let mut data = vec![128u8; width * height * 3 / 2];
        data[..width * height].fill(16);
        Self { width, height, data }
    }

    pub fn planes(&self) -> (&[u8], &[u8], &[u8]) {
        let (y, uv) = self.data.split_at(self.width * self.height);
        let (u, v) = uv.split_at(self.width * self.height / 4);
        (y, u, v)
    }
}

/// Largest even size with the aspect ratio of `w`x`h` that fits the maximum. Never upscales.
pub fn fit(w: usize, h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let even = |v: usize, max: usize| (((v as f64 * scale).round() as usize) & !1).clamp(16, max);
    (even(w, max_w), even(h, max_h))
}

/// Draws a packed BGRA picture into `out`, scaled to fit and centered on black.
///
/// The stream keeps the size it started with, so a window that is resized while
/// it is shared gets letterboxed instead of changing the video's resolution.
pub fn draw_bgra(bgra: &[u8], w: usize, h: usize, out: &mut I420) {
    if w < 2 || h < 2 || bgra.len() < w * h * 4 {
        return;
    }
    // A window with an odd size loses its last row or column instead of being resampled
    if w & !1 == out.width && h & !1 == out.height {
        convert(bgra, w * 4, out, 0, 0, out.width, out.height);
        return;
    }

    let scale = (out.width as f64 / w as f64).min(out.height as f64 / h as f64);
    let dw = (((w as f64 * scale) as usize) & !1).clamp(2, out.width);
    let dh = (((h as f64 * scale) as usize) & !1).clamp(2, out.height);
    let scaled = scale_bgra(bgra, w, h, dw, dh);
    if (dw, dh) != (out.width, out.height) {
        *out = I420::black(out.width, out.height);
    }
    let (x, y) = (((out.width - dw) / 2) & !1, ((out.height - dh) / 2) & !1);
    convert(&scaled, dw * 4, out, x, y, dw, dh);
}

#[cfg(any(windows, test))]
pub struct CursorImage {
    pub width: usize,
    pub height: usize,
    pub on_black: Vec<u8>,
    pub on_white: Vec<u8>,
}

#[cfg(any(windows, test))]
pub fn draw_cursor(bgra: &mut [u8], w: usize, h: usize, cursor: &CursorImage, x: i32, y: i32) {
    for row in 0..cursor.height {
        for column in 0..cursor.width {
            let (px, py) = (x + column as i32, y + row as i32);
            if px < 0 || py < 0 || px as usize >= w || py as usize >= h {
                continue;
            }
            let from = (row * cursor.width + column) * 4;
            let to = (py as usize * w + px as usize) * 4;
            for c in 0..3 {
                let (black, white) = (cursor.on_black[from + c] as u32, cursor.on_white[from + c] as u32);
                let behind = bgra[to + c] as u32 * white.saturating_sub(black) / 255;
                bgra[to + c] = (black + behind).min(255) as u8;
            }
        }
    }
}

/// Bilinear resize of a packed BGRA picture.
fn scale_bgra(src: &[u8], w: usize, h: usize, dw: usize, dh: usize) -> Vec<u8> {
    // Source position of each output pixel center, in 1/256 of a pixel
    let positions = |from: usize, to: usize| -> Vec<(usize, usize, u32)> {
        (0..to)
            .map(|i| {
                let p = ((i as f64 + 0.5) * from as f64 / to as f64 - 0.5).max(0.0);
                let a = (p as usize).min(from - 1);
                (a, (a + 1).min(from - 1), ((p - a as f64) * 256.0) as u32)
            })
            .collect()
    };
    let (xs, ys) = (positions(w, dw), positions(h, dh));
    let mut out = vec![0u8; dw * dh * 4];
    let band = dh.div_ceil(threads());
    in_parallel(ys.chunks(band).zip(out.chunks_mut(band * dw * 4)), |(ys, out)| {
        let mut mixed = vec![0u16; w * 4];
        for (&(y0, y1, fy), row) in ys.iter().zip(out.chunks_exact_mut(dw * 4)) {
            let top = &src[y0 * w * 4..(y0 + 1) * w * 4];
            let bottom = &src[y1 * w * 4..(y1 + 1) * w * 4];
            for ((mixed, &t), &b) in mixed.iter_mut().zip(top).zip(bottom) {
                *mixed = t as u16 * (256 - fy) as u16 + b as u16 * fy as u16;
            }
            for (&(x0, x1, fx), px) in xs.iter().zip(row.chunks_exact_mut(4)) {
                let left: &[u16; 4] = mixed[x0 * 4..][..4].try_into().unwrap();
                let right: &[u16; 4] = mixed[x1 * 4..][..4].try_into().unwrap();
                for c in 0..4 {
                    px[c] = ((left[c] as u32 * (256 - fx) + right[c] as u32 * fx + 32768) >> 16) as u8;
                }
            }
        }
    });
    out
}

fn threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get() / 2).clamp(1, 4)
}

fn in_parallel<T: Send>(bands: impl Iterator<Item = T>, work: impl Fn(T) + Sync) {
    let work = &work;
    std::thread::scope(|scope| {
        let mut bands = bands;
        let first = bands.next();
        for band in bands {
            scope.spawn(move || work(band));
        }
        first.into_iter().for_each(work);
    });
}

/// Converts `w`x`h` pixels (both even) to I420 at the even offset (`x0`, `y0`) of `out`.
fn convert(bgra: &[u8], stride: usize, out: &mut I420, x0: usize, y0: usize, w: usize, h: usize) {
    let ow = out.width;
    let (y_plane, uv) = out.data.split_at_mut(ow * out.height);
    let (u_plane, v_plane) = uv.split_at_mut(ow * out.height / 4);
    let band = (h / 2).div_ceil(threads());
    let bands = y_plane[y0 * ow..(y0 + h) * ow]
        .chunks_mut(2 * band * ow)
        .zip(u_plane[y0 / 2 * (ow / 2)..].chunks_mut(band * (ow / 2)))
        .zip(v_plane[y0 / 2 * (ow / 2)..].chunks_mut(band * (ow / 2)))
        .zip(bgra.chunks(2 * band * stride));
    in_parallel(bands, |(((y_plane, u_plane), v_plane), bgra)| {
        convert_band(bgra, stride, (y_plane, u_plane, v_plane), ow, x0, w);
    });
}

fn convert_band(
    bgra: &[u8],
    stride: usize,
    (y_plane, u_plane, v_plane): (&mut [u8], &mut [u8], &mut [u8]),
    ow: usize,
    x0: usize,
    w: usize,
) {
    let h = y_plane.len() / ow;
    for y in 0..h {
        let src = &bgra[y * stride..y * stride + w * 4];
        let dst = &mut y_plane[y * ow + x0..][..w];
        for (d, p) in dst.iter_mut().zip(src.chunks_exact(4)) {
            let (b, g, r) = (p[0] as i32, p[1] as i32, p[2] as i32);
            *d = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    }
    for y in 0..h / 2 {
        let top = &bgra[2 * y * stride..][..w * 4];
        let bottom = &bgra[(2 * y + 1) * stride..][..w * 4];
        let start = y * (ow / 2) + x0 / 2;
        let us = &mut u_plane[start..][..w / 2];
        let vs = &mut v_plane[start..][..w / 2];
        for (((u, v), t), b2) in us
            .iter_mut()
            .zip(vs.iter_mut())
            .zip(top.chunks_exact(8))
            .zip(bottom.chunks_exact(8))
        {
            let sum = |c: usize| t[c] as i32 + t[c + 4] as i32 + b2[c] as i32 + b2[c + 4] as i32;
            let (b, g, r) = (sum(0), sum(1), sum(2));
            *u = (((-26 * r - 86 * g + 112 * b + 512) >> 10) + 128) as u8;
            *v = (((112 * r - 102 * g - 10 * b + 512) >> 10) + 128) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, bgr: [u8; 3]) -> Vec<u8> {
        [bgr[0], bgr[1], bgr[2], 255].repeat(w * h)
    }

    #[test]
    fn fits_without_upscaling() {
        assert_eq!(fit(2560, 1440, 1920, 1080), (1920, 1080));
        assert_eq!(fit(801, 601, 1920, 1080), (800, 600));
        assert_eq!(fit(1000, 2000, 1920, 1080), (540, 1080));
        assert_eq!(fit(4000, 20, 1920, 1080), (1920, 16));
    }

    #[test]
    fn converts_primary_colors() {
        for (bgr, yuv) in [
            ([255, 255, 255], [235, 128, 128]),
            ([0, 0, 0], [16, 128, 128]),
            ([0, 0, 255], [63, 102, 240]),
            ([255, 0, 0], [32, 240, 118]),
        ] {
            let mut out = I420::black(16, 16);
            draw_bgra(&solid(17, 17, bgr), 17, 17, &mut out);
            let (y, u, v) = out.planes();
            for (plane, want) in [(y, yuv[0]), (u, yuv[1]), (v, yuv[2])] {
                assert!(plane.iter().all(|&p| p.abs_diff(want) <= 1), "{bgr:?}: {} != {want}", plane[0]);
            }
        }
    }

    #[test]
    fn resized_window_is_letterboxed() {
        let mut out = I420::black(64, 32);
        draw_bgra(&solid(100, 100, [255, 255, 255]), 100, 100, &mut out);
        let row = &out.planes().0[16 * 64..17 * 64];
        assert_eq!((row[0], row[32], row[63]), (16, 235, 16));
        // Back to a shape that fills the frame: no trace of the bars is left
        draw_bgra(&solid(128, 64, [255, 255, 255]), 128, 64, &mut out);
        assert!(out.planes().0.iter().all(|&y| y == 235));
    }

    #[test]
    fn cursor_blends_and_stays_inside_the_picture() {
        let gray = |values: [u8; 4]| values.iter().flat_map(|&v| [v, v, v, 0]).collect::<Vec<u8>>();
        let cursor =
            CursorImage { width: 4, height: 1, on_black: gray([0, 255, 50, 0]), on_white: gray([255, 255, 178, 0]) };
        let mut picture = solid(4, 2, [100, 100, 100]);
        draw_cursor(&mut picture, 4, 2, &cursor, 0, 1);
        let row: Vec<u8> = picture[16..].chunks(4).map(|px| px[0]).collect();
        assert_eq!(row, [100, 255, 100, 0]);
        assert_eq!(picture[..16], solid(4, 1, [100, 100, 100]));
        for (x, y) in [(-3, 0), (3, 1), (-9, -9), (9, 9)] {
            draw_cursor(&mut picture, 4, 2, &cursor, x, y);
        }
    }

    #[test]
    fn any_size_is_safe() {
        for (w, h) in [(1, 1), (2, 2), (3, 500), (700, 3), (1921, 1081)] {
            let mut out = I420::black(320, 180);
            draw_bgra(&solid(w, h, [1, 2, 3]), w, h, &mut out);
        }
    }
}
