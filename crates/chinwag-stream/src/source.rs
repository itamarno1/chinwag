//! Where video frames come from.

/// One video frame in BGRA byte order (what screen capture usually delivers).
#[derive(Clone)]
pub struct Frame {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

/// Something that produces frames. Called once per frame interval from the
/// sending thread; return `None` to skip a frame (e.g. nothing new yet).
pub trait FrameSource: Send + 'static {
    /// The source's native size; the stream is encoded at this size, scaled
    /// down to fit the stream's maximum resolution.
    fn size(&self) -> (usize, usize);
    fn frame(&mut self) -> Option<Frame>;
    /// True once the source has stopped for good (e.g. sharing was ended
    /// from the desktop's own controls).
    fn ended(&self) -> bool {
        false
    }
}

/// A moving test pattern: colour bars, a bouncing square and a progress bar,
/// so a viewer can tell the stream is live without sharing anything real.
pub struct TestPattern {
    width: usize,
    height: usize,
    background: Vec<u8>,
    n: u64,
}

impl TestPattern {
    pub fn new(width: usize, height: usize) -> Self {
        // White, yellow, cyan, green, magenta, red, blue, black (BGRA).
        const BARS: [[u8; 4]; 8] = [
            [235, 235, 235, 255],
            [16, 235, 235, 255],
            [235, 235, 16, 255],
            [16, 235, 16, 255],
            [235, 16, 235, 255],
            [16, 16, 235, 255],
            [235, 16, 16, 255],
            [16, 16, 16, 255],
        ];
        let mut background = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let c = if y < height * 2 / 3 { BARS[x * 8 / width] } else { [40, 40, 40, 255] };
                background[(y * width + x) * 4..][..4].copy_from_slice(&c);
            }
        }
        Self { width, height, background, n: 0 }
    }

    fn fill(&self, buf: &mut [u8], x0: usize, y0: usize, w: usize, h: usize, c: [u8; 4]) {
        for y in y0..(y0 + h).min(self.height) {
            for x in x0..(x0 + w).min(self.width) {
                buf[(y * self.width + x) * 4..][..4].copy_from_slice(&c);
            }
        }
    }
}

impl FrameSource for TestPattern {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn frame(&mut self) -> Option<Frame> {
        let mut bgra = self.background.clone();
        let (w, h) = (self.width, self.height);
        let size = h / 6;
        // Bounce a square across the bottom third.
        let span_x = w.saturating_sub(size).max(1) as u64;
        let t = self.n * 8 % (2 * span_x);
        let x = if t < span_x { t } else { 2 * span_x - t } as usize;
        let lane = h * 2 / 3 + (h / 3).saturating_sub(size) / 2;
        self.fill(&mut bgra, x, lane, size, size, [255, 255, 255, 255]);
        // A progress bar that fills every two seconds at 30 fps.
        let progress = (self.n % 60) as usize * w / 60;
        self.fill(&mut bgra, 0, h - h / 40 - 1, progress, h / 40, [60, 200, 255, 255]);
        self.n += 1;
        Some(Frame { width: w, height: h, bgra })
    }
}

/// Box-filter scaling of a BGRA image (good for downscaling screens).
pub fn scale_bgra(src: &[u8], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u8> {
    let mut out = vec![0u8; dw * dh * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh).div_ceil(dh).clamp(y0 + 1, sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw).div_ceil(dw).clamp(x0 + 1, sw);
            let mut acc = [0u32; 4];
            for y in y0..y1 {
                let row = &src[(y * sw + x0) * 4..(y * sw + x1) * 4];
                for px in row.as_chunks::<4>().0 {
                    for c in 0..4 {
                        acc[c] += px[c] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (dy * dw + dx) * 4;
            for c in 0..4 {
                out[o + c] = (acc[c] / n) as u8;
            }
        }
    }
    out
}

/// Largest even size that fits in `max_w`×`max_h` keeping the aspect ratio.
pub fn fit_size(w: usize, h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    if w == 0 || h == 0 {
        return (max_w & !1, max_h & !1);
    }
    let scale = (max_w as f64 / w as f64).min(max_h as f64 / h as f64).min(1.0);
    let fw = ((w as f64 * scale) as usize).max(2) & !1;
    let fh = ((h as f64 * scale) as usize).max(2) & !1;
    (fw, fh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pattern_moves() {
        let mut p = TestPattern::new(320, 180);
        let a = p.frame().unwrap();
        let b = p.frame().unwrap();
        assert_eq!(a.bgra.len(), 320 * 180 * 4);
        assert_ne!(a.bgra, b.bgra);
    }

    #[test]
    fn scaling_averages_and_fits() {
        // 2x2 checkerboard of 0 and 200 averages to 100.
        let src = [0, 0, 0, 255, 200, 200, 200, 255, 200, 200, 200, 255, 0, 0, 0, 255];
        assert_eq!(scale_bgra(&src, 2, 2, 1, 1), vec![100, 100, 100, 255]);
        assert_eq!(fit_size(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit_size(2560, 1440, 1280, 720), (1280, 720));
        assert_eq!(fit_size(1000, 1000, 1280, 720), (720, 720));
        assert_eq!(fit_size(801, 601, 1280, 720), (800, 600));
    }
}
