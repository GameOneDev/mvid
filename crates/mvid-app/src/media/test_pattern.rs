//! Synthetic test source: moving colour bars, a bouncing box and a frame
//! counter / timestamp. Used by `--test-pattern` and by tests.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use super::rgba_to_i420;
use super::source::{FrameOut, sleep_until};

/// SMPTE-like bar colours (RGBA).
const BARS: [[u8; 4]; 8] = [
    [235, 235, 235, 255],
    [235, 235, 16, 255],
    [16, 235, 235, 255],
    [16, 235, 16, 255],
    [235, 16, 235, 255],
    [235, 16, 16, 255],
    [16, 16, 235, 255],
    [16, 16, 16, 255],
];

/// 3x5 bitmap digits, one row per entry, MSB = leftmost pixel.
const DIGITS: [[u8; 5]; 11] = [
    [0b111, 0b101, 0b101, 0b101, 0b111], // 0
    [0b010, 0b110, 0b010, 0b010, 0b111], // 1
    [0b111, 0b001, 0b111, 0b100, 0b111], // 2
    [0b111, 0b001, 0b111, 0b001, 0b111], // 3
    [0b101, 0b101, 0b111, 0b001, 0b001], // 4
    [0b111, 0b100, 0b111, 0b001, 0b111], // 5
    [0b111, 0b100, 0b111, 0b101, 0b111], // 6
    [0b111, 0b001, 0b010, 0b010, 0b010], // 7
    [0b111, 0b101, 0b111, 0b101, 0b111], // 8
    [0b111, 0b101, 0b111, 0b001, 0b111], // 9
    [0b000, 0b010, 0b000, 0b010, 0b000], // :
];

/// Renders test pattern frames.
#[derive(Clone, Debug)]
pub struct TestPattern {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

impl TestPattern {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        Self {
            width: width.max(16) & !1,
            height: height.max(16) & !1,
            fps: fps.clamp(1, 60),
        }
    }

    /// Starts this pattern as a local `kind` source (tests and tools that
    /// do not use libwebrtc types themselves).
    pub fn start_local(
        &self,
        kind: mvid_proto::StreamKind,
    ) -> std::io::Result<super::source::LocalVideo> {
        let p = self.clone();
        super::source::LocalVideo::start(
            kind,
            "Test pattern",
            livekit::webrtc::prelude::VideoResolution {
                width: self.width,
                height: self.height,
            },
            None,
            move |out, stop| p.run(out, stop),
        )
    }

    /// Render frame `n` (at `elapsed_ms` since start) into `buf` as RGBA.
    pub fn render_rgba(&self, n: u64, elapsed_ms: u64, buf: &mut Vec<u8>) {
        let (w, h) = (self.width as usize, self.height as usize);
        buf.resize(w * h * 4, 0);
        let bar_w = w.div_ceil(BARS.len());
        let shift = (n as usize * 4) % w;
        // Bars over the top 3/4, a grey ramp below.
        let bars_h = h * 3 / 4;
        for y in 0..h {
            let row = &mut buf[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let px = &mut row[x * 4..x * 4 + 4];
                if y < bars_h {
                    let bar = ((x + shift) % w) / bar_w;
                    px.copy_from_slice(&BARS[bar.min(BARS.len() - 1)]);
                } else {
                    let v = (x * 255 / w.max(1)) as u8;
                    px.copy_from_slice(&[v, v, v, 255]);
                }
            }
        }
        // Bouncing box.
        let bs = (h / 6).min(w / 2).max(2);
        let period_x = (w - bs).max(1) * 2;
        let period_y = (h - bs).max(1) * 2;
        let tx = (n as usize * 7) % period_x;
        let ty = (n as usize * 5) % period_y;
        let bx = if tx < w - bs { tx } else { period_x - tx };
        let by = if ty < h - bs { ty } else { period_y - ty };
        self.fill_rect(buf, bx, by, bs, bs, [255, 128, 0, 255]);

        // Counter "nnnnnn" and timestamp "mm:ss" in the top-left corner.
        let scale = (h / 60).max(2);
        let text_h = 5 * scale + 2 * scale;
        let chars = format!(
            "{:06} {:02}:{:02}",
            n % 1_000_000,
            (elapsed_ms / 60_000) % 100,
            (elapsed_ms / 1000) % 60
        );
        let text_w = chars.len() * 4 * scale + 2 * scale;
        self.fill_rect(buf, 0, 0, text_w.min(w), text_h.min(h), [0, 0, 0, 255]);
        let mut cx = scale;
        for ch in chars.chars() {
            let glyph = match ch {
                '0'..='9' => Some(DIGITS[(ch as u8 - b'0') as usize]),
                ':' => Some(DIGITS[10]),
                _ => None,
            };
            if let Some(g) = glyph {
                for (gy, bits) in g.iter().enumerate() {
                    for gx in 0..3 {
                        if bits & (0b100 >> gx) != 0 {
                            self.fill_rect(
                                buf,
                                cx + gx * scale,
                                scale + gy * scale,
                                scale,
                                scale,
                                [255, 255, 255, 255],
                            );
                        }
                    }
                }
            }
            cx += 4 * scale;
        }
    }

    fn fill_rect(&self, buf: &mut [u8], x0: usize, y0: usize, rw: usize, rh: usize, c: [u8; 4]) {
        let (w, h) = (self.width as usize, self.height as usize);
        for y in y0..(y0 + rh).min(h) {
            for x in x0..(x0 + rw).min(w) {
                let i = (y * w + x) * 4;
                buf[i..i + 4].copy_from_slice(&c);
            }
        }
    }

    /// Capture loop for [`super::source::LocalVideo::start`].
    pub fn run(self, out: FrameOut, stop: Arc<AtomicBool>) {
        let start = Instant::now();
        let mut next = start;
        let mut rgba = Vec::new();
        let mut n: u64 = 0;
        loop {
            if !sleep_until(next, &stop) {
                break;
            }
            self.render_rgba(n, start.elapsed().as_millis() as u64, &mut rgba);
            match rgba_to_i420(&rgba, self.width, self.height) {
                Some(buf) => out.push(buf),
                None => {
                    tracing::error!("test pattern conversion failed");
                    break;
                }
            }
            n += 1;
            // The rate cap may change while running (settings).
            let interval = out.interval(self.fps);
            next += interval;
            // Don't try to catch up after a stall.
            let now = Instant::now();
            if next + interval < now {
                next = now;
            }
        }
        tracing::debug!(frames = n, "test pattern stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_changes_between_frames() {
        let p = TestPattern::new(320, 180, 30);
        let mut a = Vec::new();
        let mut b = Vec::new();
        p.render_rgba(0, 0, &mut a);
        p.render_rgba(1, 33, &mut b);
        assert_eq!(a.len(), 320 * 180 * 4);
        assert_ne!(a, b);
        // Alpha is always opaque.
        assert!(a.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
        // Counter area is drawn (white pixels present in the top-left box).
        let white = (0..20)
            .flat_map(|y| (0..60).map(move |x| (y, x)))
            .any(|(y, x)| a[(y * 320 + x) * 4] == 255 && a[(y * 320 + x) * 4 + 2] == 255);
        assert!(white);
    }

    #[test]
    fn odd_sizes_are_made_even() {
        let p = TestPattern::new(321, 3, 0);
        assert_eq!((p.width, p.height, p.fps), (320, 16, 1));
        let mut v = Vec::new();
        p.render_rgba(123456789, 999_999, &mut v);
        assert_eq!(v.len(), 320 * 16 * 4);
    }
}
