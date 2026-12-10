//! The window that shows a stream you're watching (winit + softbuffer, so
//! it works on Wayland and X11 without a GPU API).
//!
//! winit allows one event loop per process, so it runs on its own thread
//! for the whole session and opens or closes the window on request.

use chinwag_stream::{FrameSlot, VideoFrame};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::platform::wayland::EventLoopBuilderExtWayland;
use winit::window::{Window, WindowId};

enum Cmd {
    Open { title: String, frames: Arc<FrameSlot>, on_close: Box<dyn Fn() + Send> },
    Close,
    Redraw,
}

static LOOP: OnceLock<Result<Mutex<EventLoopProxy<Cmd>>, String>> = OnceLock::new();

fn proxy() -> Result<EventLoopProxy<Cmd>, String> {
    let started = LOOP.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new().name("chinwag-window".into()).spawn(move || {
            let built = EventLoop::<Cmd>::with_user_event().with_any_thread(true).build();
            let event_loop = match built {
                Ok(l) => l,
                Err(e) => {
                    let _ = tx.send(Err(format!("can't open windows here ({e})")));
                    return;
                }
            };
            event_loop.set_control_flow(ControlFlow::Wait);
            let _ = tx.send(Ok(event_loop.create_proxy()));
            if let Err(e) = event_loop.run_app(&mut Viewer::default()) {
                tracing::warn!("window loop ended: {e}");
            }
        });
        if let Err(e) = spawned {
            return Err(e.to_string());
        }
        match rx.recv() {
            Ok(Ok(p)) => Ok(Mutex::new(p)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the window thread stopped".into()),
        }
    });
    match started {
        Ok(p) => Ok(p.lock().unwrap_or_else(|e| e.into_inner()).clone()),
        Err(e) => Err(e.clone()),
    }
}

/// An open stream window. Dropping it closes the window.
pub struct VideoWindow {
    proxy: EventLoopProxy<Cmd>,
}

impl Drop for VideoWindow {
    fn drop(&mut self) {
        let _ = self.proxy.send_event(Cmd::Close);
    }
}

impl VideoWindow {
    /// Opens a window showing `frames`. `on_close` runs when the user
    /// closes it (not when it's dropped).
    pub fn open(title: String, frames: Arc<FrameSlot>, on_close: impl Fn() + Send + 'static) -> Result<Self, String> {
        let proxy = proxy()?;
        let redraw = proxy.clone();
        frames.on_frame(move || {
            let _ = redraw.send_event(Cmd::Redraw);
        });
        proxy
            .send_event(Cmd::Open { title, frames, on_close: Box::new(on_close) })
            .map_err(|_| "the window thread stopped".to_string())?;
        Ok(Self { proxy })
    }
}

struct Open {
    window: Rc<Window>,
    surface: softbuffer::Surface<Rc<Window>, Rc<Window>>,
    frames: Arc<FrameSlot>,
    on_close: Box<dyn Fn() + Send>,
}

#[derive(Default)]
struct Viewer {
    open: Option<Open>,
}

impl ApplicationHandler<Cmd> for Viewer {
    fn resumed(&mut self, _: &ActiveEventLoop) {}

    fn user_event(&mut self, el: &ActiveEventLoop, cmd: Cmd) {
        match cmd {
            Cmd::Open { title, frames, on_close } => {
                self.open = None;
                let attrs = Window::default_attributes()
                    .with_title(title)
                    .with_inner_size(LogicalSize::new(960.0, 540.0))
                    .with_min_inner_size(LogicalSize::new(160.0, 90.0));
                let opened = el.create_window(attrs).map_err(|e| e.to_string()).and_then(|w| {
                    let w = Rc::new(w);
                    let ctx = softbuffer::Context::new(w.clone()).map_err(|e| e.to_string())?;
                    let surface = softbuffer::Surface::new(&ctx, w.clone()).map_err(|e| e.to_string())?;
                    Ok((w, surface))
                });
                match opened {
                    Ok((window, surface)) => {
                        window.request_redraw();
                        self.open = Some(Open { window, surface, frames, on_close });
                    }
                    Err(e) => {
                        tracing::warn!("could not open the stream window: {e}");
                        on_close();
                    }
                }
            }
            Cmd::Close => self.open = None,
            Cmd::Redraw => {
                if let Some(o) = &self.open {
                    o.window.request_redraw();
                }
            }
        }
    }

    fn window_event(&mut self, _: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(o) = self.open.as_mut().filter(|o| o.window.id() == id) else { return };
        match event {
            WindowEvent::CloseRequested
            | WindowEvent::KeyboardInput {
                event: KeyEvent { logical_key: Key::Named(NamedKey::Escape), state: ElementState::Pressed, .. },
                ..
            } => {
                (o.on_close)();
                self.open = None;
            }
            WindowEvent::Resized(_) => o.window.request_redraw(),
            WindowEvent::RedrawRequested => {
                if let Err(e) = draw(o) {
                    tracing::debug!("stream window draw failed: {e}");
                }
            }
            _ => {}
        }
    }
}

fn draw(o: &mut Open) -> Result<(), String> {
    let size = o.window.inner_size();
    let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else { return Ok(()) };
    o.surface.resize(w, h).map_err(|e| e.to_string())?;
    let mut buf = o.surface.buffer_mut().map_err(|e| e.to_string())?;
    let frame = o.frames.latest();
    fit_into(&mut buf, w.get() as usize, h.get() as usize, frame.as_deref());
    buf.present().map_err(|e| e.to_string())
}

/// Draws `frame` letterboxed into a `w`×`h` 0RGB buffer (nearest neighbour).
fn fit_into(buf: &mut [u32], w: usize, h: usize, frame: Option<&VideoFrame>) {
    buf.fill(0);
    let Some(f) = frame.filter(|f| f.width > 0 && f.height > 0) else { return };
    let scale = (w as f64 / f.width as f64).min(h as f64 / f.height as f64);
    let (dw, dh) = (((f.width as f64 * scale) as usize).max(1), ((f.height as f64 * scale) as usize).max(1));
    let (x0, y0) = ((w - dw.min(w)) / 2, (h - dh.min(h)) / 2);
    let xs: Vec<usize> = (0..dw.min(w)).map(|x| (x * f.width / dw).min(f.width - 1)).collect();
    for y in 0..dh.min(h) {
        let sy = (y * f.height / dh).min(f.height - 1);
        let src = &f.rgba[sy * f.width * 4..(sy + 1) * f.width * 4];
        let row = &mut buf[(y0 + y) * w + x0..(y0 + y) * w + x0 + xs.len()];
        for (d, &sx) in row.iter_mut().zip(&xs) {
            let p = &src[sx * 4..sx * 4 + 3];
            *d = (p[0] as u32) << 16 | (p[1] as u32) << 8 | p[2] as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens a real window with a moving pattern for two seconds; run with
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_window() {
        use chinwag_stream::source::FrameSource;
        let slot = Arc::new(FrameSlot::default());
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let c = closed.clone();
        let win = VideoWindow::open("chinwag window test".into(), slot.clone(), move || {
            c.store(true, std::sync::atomic::Ordering::Relaxed)
        })
        .unwrap();
        let mut pattern = chinwag_stream::TestPattern::new(640, 360);
        for _ in 0..60 {
            let f = pattern.frame().unwrap();
            let mut rgba = f.bgra.clone();
            for px in rgba.chunks_mut(4) {
                px.swap(0, 2);
            }
            slot.publish_for_test(VideoFrame { width: 640, height: 360, rgba });
            std::thread::sleep(std::time::Duration::from_millis(33));
        }
        drop(win);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!closed.load(std::sync::atomic::Ordering::Relaxed), "the window failed to open");
    }

    #[test]
    fn letterboxes_and_scales() {
        // 2x1 frame: red, blue. Into a 4x4 buffer: 4x2 picture, centred.
        let f = VideoFrame { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] };
        let mut buf = vec![7u32; 16];
        fit_into(&mut buf, 4, 4, Some(&f));
        assert_eq!(&buf[0..4], &[0, 0, 0, 0]);
        assert_eq!(&buf[4..8], &[0xFF0000, 0xFF0000, 0x0000FF, 0x0000FF]);
        assert_eq!(&buf[8..12], &[0xFF0000, 0xFF0000, 0x0000FF, 0x0000FF]);
        assert_eq!(&buf[12..16], &[0, 0, 0, 0]);
    }
}
