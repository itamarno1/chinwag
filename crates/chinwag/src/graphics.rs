//! Showing a stream inside the terminal: the kitty graphics protocol where
//! the terminal supports it, half-block characters (two coloured pixels per
//! cell) everywhere else.

use base64::Engine;
use chinwag_stream::VideoFrame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use std::io::Write;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Graphics {
    Kitty,
    HalfBlocks,
}

static MODE: OnceLock<Graphics> = OnceLock::new();

/// How images can be drawn (`detect` must have run; half-blocks otherwise).
pub fn mode() -> Graphics {
    *MODE.get().unwrap_or(&Graphics::HalfBlocks)
}

/// Asks the terminal whether it speaks the kitty graphics protocol. Must run
/// in raw mode before anything else reads the terminal's input.
/// `CHINWAG_GRAPHICS=kitty|halfblocks` skips the question.
pub fn detect() -> Graphics {
    *MODE.get_or_init(|| {
        match std::env::var("CHINWAG_GRAPHICS").as_deref() {
            Ok("kitty") => return Graphics::Kitty,
            Ok("halfblocks") => return Graphics::HalfBlocks,
            _ => {}
        }
        let reply = query_terminal(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c", Duration::from_millis(400));
        let kitty = contains(&reply, b"_Gi=31;OK");
        tracing::info!(kitty, "terminal graphics");
        if kitty { Graphics::Kitty } else { Graphics::HalfBlocks }
    })
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// Writes `query` and reads the reply until the Primary Device Attributes
/// answer (`ESC [ ? … c`), which every terminal sends, or a timeout.
fn query_terminal(query: &[u8], wait: Duration) -> Vec<u8> {
    let mut out = std::io::stdout();
    if out.write_all(query).and_then(|_| out.flush()).is_err() {
        return Vec::new();
    }
    let deadline = Instant::now() + wait;
    let mut reply = Vec::new();
    let mut buf = [0u8; 256];
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd; reading into a stack buffer of its size.
        let n = unsafe {
            if libc::poll(&mut fds, 1, left.as_millis().max(1) as i32) <= 0 {
                break;
            }
            libc::read(0, buf.as_mut_ptr().cast(), buf.len())
        };
        if n <= 0 {
            break;
        }
        reply.extend_from_slice(&buf[..n as usize]);
        if let Some(i) = reply.windows(3).position(|w| w == b"\x1b[?")
            && reply[i..].contains(&b'c')
        {
            break;
        }
    }
    reply
}

/// Terminal cell size in pixels (8×16 if the terminal doesn't say).
pub fn cell_size() -> (u32, u32) {
    match crossterm::terminal::window_size() {
        Ok(s) if s.width > 0 && s.height > 0 && s.columns > 0 && s.rows > 0 => {
            ((s.width / s.columns).max(1) as u32, (s.height / s.rows).max(1) as u32)
        }
        _ => (8, 16),
    }
}

/// Rows a picture of `width`×`height` needs at `cols` columns.
pub fn rows_for(cols: u16, width: usize, height: usize) -> u16 {
    if width == 0 {
        return 0;
    }
    let (cw, ch) = cell_size();
    let px_w = cols as f64 * cw as f64;
    (px_w * height as f64 / width as f64 / ch as f64).ceil() as u16
}

/// Scales `f` into a `w`×`h` RGB picture, letterboxed in black.
fn fit_rgb(f: &VideoFrame, w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 3];
    if f.width == 0 || f.height == 0 || w == 0 || h == 0 {
        return out;
    }
    let scale = (w as f64 / f.width as f64).min(h as f64 / f.height as f64);
    let (dw, dh) = (((f.width as f64 * scale) as usize).clamp(1, w), ((f.height as f64 * scale) as usize).clamp(1, h));
    let small = chinwag_stream::source::scale_bgra(&f.rgba, f.width, f.height, dw, dh);
    let (x0, y0) = ((w - dw) / 2, (h - dh) / 2);
    for y in 0..dh {
        for x in 0..dw {
            let s = &small[(y * dw + x) * 4..][..3];
            out[((y0 + y) * w + x0 + x) * 3..][..3].copy_from_slice(s);
        }
    }
    out
}

/// The picture as half-block lines: `▀` with the top pixel as foreground
/// and the bottom pixel as background.
pub fn halfblock_lines(f: &VideoFrame, cols: u16, rows: u16) -> Vec<Line<'static>> {
    let (w, h) = (cols as usize, rows as usize * 2);
    let rgb = fit_rgb(f, w, h);
    let px = |x: usize, y: usize| {
        let p = &rgb[(y * w + x) * 3..][..3];
        Color::Rgb(p[0], p[1], p[2])
    };
    (0..rows as usize)
        .map(|r| {
            Line::from(
                (0..w)
                    .map(|x| Span::styled("▀", Style::new().fg(px(x, r * 2)).bg(px(x, r * 2 + 1))))
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

/// Largest picture sent to the terminal (pixels wide); kitty scales it up.
const KITTY_MAX_WIDTH: u32 = 960;
/// At most this often (about 20 pictures a second).
const KITTY_EVERY: Duration = Duration::from_millis(50);

/// The stream picture drawn with kitty graphics. Two image IDs take turns
/// so the old picture stays up until the new one is placed.
#[derive(Default)]
pub struct KittyView {
    shown: Option<(Rect, u64, u32)>,
    last: Option<Instant>,
}

impl KittyView {
    /// Shows `frame` (number `counter`) in `area`, or removes the picture
    /// when `area` is `None`. Call after each screen update.
    pub fn update(
        &mut self,
        out: &mut impl Write,
        area: Option<Rect>,
        frame: Option<&VideoFrame>,
        counter: u64,
    ) -> std::io::Result<()> {
        let (Some(area), Some(frame)) = (area.filter(|a| a.width > 0 && a.height > 0), frame) else {
            if let Some((_, _, id)) = self.shown.take() {
                write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
                out.flush()?;
            }
            return Ok(());
        };
        let moved = self.shown.is_none_or(|(a, _, _)| a != area);
        if !moved && self.shown.is_some_and(|(_, c, _)| c == counter) {
            return Ok(());
        }
        if !moved && self.last.is_some_and(|t| t.elapsed() < KITTY_EVERY) {
            return Ok(());
        }
        self.last = Some(Instant::now());
        let (cw, ch) = cell_size();
        let (mut pw, mut ph) = (area.width as u32 * cw, area.height as u32 * ch);
        if pw > KITTY_MAX_WIDTH {
            ph = ph * KITTY_MAX_WIDTH / pw;
            pw = KITTY_MAX_WIDTH;
        }
        let rgb = fit_rgb(frame, pw as usize, ph.max(1) as usize);
        let id = match self.shown {
            Some((_, _, 1)) => 2,
            _ => 1,
        };
        let data = base64::engine::general_purpose::STANDARD.encode(&rgb);
        let mut buf = Vec::with_capacity(data.len() + data.len() / 4096 * 16 + 128);
        // Save the cursor, go to the area, send the picture in chunks, come back.
        write!(buf, "\x1b7\x1b[{};{}H", area.y + 1, area.x + 1)?;
        let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            if i == 0 {
                write!(
                    buf,
                    "\x1b_Ga=T,f=24,s={pw},v={},i={id},p=1,c={},r={},C=1,q=2,m={more};",
                    ph.max(1),
                    area.width,
                    area.height
                )?;
            } else {
                write!(buf, "\x1b_Gm={more};")?;
            }
            buf.extend_from_slice(chunk);
            buf.extend_from_slice(b"\x1b\\");
        }
        if let Some((_, _, old)) = self.shown {
            write!(buf, "\x1b_Ga=d,d=I,i={old},q=2\x1b\\")?;
        }
        buf.extend_from_slice(b"\x1b8");
        out.write_all(&buf)?;
        out.flush()?;
        self.shown = Some((area, counter, id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> VideoFrame {
        // 2x1: red, blue
        VideoFrame { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] }
    }

    #[test]
    fn letterboxed_rgb() {
        let rgb = fit_rgb(&frame(), 2, 2);
        // A 2x1 picture in a 2x2 box: one row of black above... (centred: y0 = 0)
        assert_eq!(&rgb[0..6], &[255, 0, 0, 0, 0, 255]);
        assert_eq!(&rgb[6..12], &[0, 0, 0, 0, 0, 0]);
    }

    #[test]
    fn halfblocks_pair_pixels() {
        let lines = halfblock_lines(&frame(), 2, 1);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans[0].style.fg, Some(Color::Rgb(255, 0, 0)));
        assert_eq!(lines[0].spans[0].style.bg, Some(Color::Rgb(0, 0, 0)));
        assert_eq!(lines[0].spans[1].style.fg, Some(Color::Rgb(0, 0, 255)));
    }

    #[test]
    fn kitty_sends_chunks_swaps_ids_and_deletes() {
        let mut v = KittyView::default();
        let mut out = Vec::new();
        let area = Rect::new(4, 2, 10, 5);
        let big = VideoFrame { width: 640, height: 360, rgba: vec![128; 640 * 360 * 4] };
        v.update(&mut out, Some(area), Some(&big), 1).unwrap();
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.starts_with("\x1b7\x1b[3;5H\x1b_Ga=T,f=24,"), "{}", &s[..40]);
        assert!(s.contains("i=1,p=1,c=10,r=5,C=1,q=2,m=1;"));
        assert!(s.contains("\x1b_Gm=0;"));
        assert!(s.ends_with("\x1b8"));
        // Same frame: nothing new is sent.
        out.clear();
        v.update(&mut out, Some(area), Some(&big), 1).unwrap();
        assert!(out.is_empty());
        // Next frame (after the rate limit): the other id, then the old one goes.
        v.last = None;
        v.update(&mut out, Some(area), Some(&big), 2).unwrap();
        let s = String::from_utf8_lossy(&out).to_string();
        assert!(s.contains(",i=2,") && s.contains("a=d,d=I,i=1,"));
        out.clear();
        v.update(&mut out, None, None, 2).unwrap();
        assert_eq!(String::from_utf8_lossy(&out), "\x1b_Ga=d,d=I,i=2,q=2\x1b\\");
    }
}
