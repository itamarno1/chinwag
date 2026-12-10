//! Screen capture through the XDG desktop portal (the system's "share your
//! screen" dialog) and PipeWire. Works on Wayland and X11 desktops that ship
//! xdg-desktop-portal (GNOME, KDE, wlroots with xdg-desktop-portal-wlr...).

use crate::source::{Frame, FrameSource};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use futures_util::StreamExt;
use pipewire as pw;
use pw::spa;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Shared between the PipeWire thread and the frame source.
#[derive(Default)]
struct Slot {
    latest: Mutex<Option<Frame>>,
    size: Mutex<(usize, usize)>,
    ended: AtomicBool,
}

/// A screen or window chosen in the portal dialog.
pub struct ScreenCapture {
    slot: Arc<Slot>,
    quit: Option<pw::channel::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Tells the portal task to close the session (ending the screencast).
    close: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        if let Some(q) = self.quit.take() {
            let _ = q.send(());
        }
        if let Some(c) = self.close.take() {
            let _ = c.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("screen sharing was cancelled")]
    Cancelled,
    #[error("screen sharing isn't available: {0}")]
    Portal(String),
    #[error("couldn't read the shared screen: {0}")]
    PipeWire(String),
}

impl ScreenCapture {
    /// Shows the system dialog to pick a screen or window, then starts
    /// receiving frames. The cursor is drawn into the video.
    pub async fn open() -> Result<ScreenCapture, CaptureError> {
        let portal = |e: ashpd::Error| match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => CaptureError::Cancelled,
            other => CaptureError::Portal(other.to_string()),
        };
        let proxy = Screencast::new().await.map_err(portal)?;
        let session = proxy.create_session(Default::default()).await.map_err(portal)?;
        let cursor = if proxy.available_cursor_modes().await.map_err(portal)?.contains(CursorMode::Embedded) {
            CursorMode::Embedded
        } else {
            CursorMode::Hidden
        };
        proxy
            .select_sources(
                &session,
                SelectSourcesOptions::default()
                    .set_cursor_mode(cursor)
                    .set_sources(SourceType::Monitor | SourceType::Window)
                    .set_multiple(false)
                    .set_persist_mode(PersistMode::DoNot),
            )
            .await
            .map_err(portal)?;
        let streams =
            proxy.start(&session, None, Default::default()).await.map_err(portal)?.response().map_err(portal)?;
        let stream = streams.streams().first().ok_or(CaptureError::Cancelled)?;
        let node = stream.pipe_wire_node_id();
        let portal_size = stream.size().map(|(w, h)| (w.max(0) as usize, h.max(0) as usize));
        let fd = proxy.open_pipe_wire_remote(&session, Default::default()).await.map_err(portal)?;

        let slot = Arc::new(Slot::default());
        if let Some(s) = portal_size {
            *crate::lock(&slot.size) = s;
        }
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let (quit_tx, quit_rx) = pw::channel::channel::<()>();
        let thread_slot = slot.clone();
        let thread = std::thread::Builder::new()
            .name("chinwag-capture".into())
            .spawn(move || {
                if let Err(e) = run_pipewire(fd, node, thread_slot.clone(), quit_rx, ready_tx.clone()) {
                    let _ = ready_tx.send(Err(e));
                }
                thread_slot.ended.store(true, Ordering::Relaxed);
            })
            .map_err(|e| CaptureError::PipeWire(e.to_string()))?;

        // Wait for the first frame so the size is known.
        let wait = tokio::task::spawn_blocking(move || ready_rx.recv_timeout(Duration::from_secs(10)));
        match wait.await {
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(e))) => return Err(CaptureError::PipeWire(e)),
            _ => return Err(CaptureError::PipeWire("no picture arrived from the screen share".into())),
        }
        // Watch for the desktop ending the share (e.g. GNOME's "stop sharing"
        // indicator), which closes the portal session without touching the
        // PipeWire stream. Also close the session when we stop first.
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let watch = slot.clone();
        tokio::spawn(async move {
            let closed = match session.receive_closed().await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!("can't watch the screen share session: {e}");
                    let _ = close_rx.await;
                    let _ = session.close().await;
                    return;
                }
            };
            let mut closed = std::pin::pin!(closed);
            tokio::select! {
                _ = closed.next() => {
                    tracing::info!("screen share ended by the desktop");
                    watch.ended.store(true, Ordering::Relaxed);
                }
                _ = close_rx => {
                    let _ = session.close().await;
                }
            }
            drop(proxy);
        });
        Ok(ScreenCapture { slot, quit: Some(quit_tx), thread: Some(thread), close: Some(close_tx) })
    }
}

impl FrameSource for ScreenCapture {
    fn size(&self) -> (usize, usize) {
        *crate::lock(&self.slot.size)
    }

    fn frame(&mut self) -> Option<Frame> {
        // Reuse the last picture when the screen hasn't changed.
        crate::lock(&self.slot.latest).clone()
    }

    fn ended(&self) -> bool {
        self.slot.ended.load(Ordering::Relaxed)
    }
}

struct StreamData {
    format: spa::param::video::VideoInfoRaw,
    slot: Arc<Slot>,
    ready: Option<std::sync::mpsc::Sender<Result<(), String>>>,
}

/// Copies one buffer into a tightly packed BGRA frame.
fn copy_frame(src: &[u8], width: usize, height: usize, stride: usize, rgb_order: bool) -> Option<Frame> {
    let row = width * 4;
    if stride < row || src.len() < stride * (height - 1) + row {
        return None;
    }
    let mut bgra = Vec::with_capacity(row * height);
    for y in 0..height {
        bgra.extend_from_slice(&src[y * stride..y * stride + row]);
    }
    if rgb_order {
        for px in bgra.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }
    // Opaque alpha (BGRx/RGBx leave it undefined).
    for px in bgra.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    Some(Frame { width, height, bgra })
}

fn run_pipewire(
    fd: OwnedFd,
    node: u32,
    slot: Arc<Slot>,
    quit: pw::channel::Receiver<()>,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    pw::init();
    let mainloop = pw::main_loop::MainLoopRc::new(None).map_err(|e| e.to_string())?;
    let context = pw::context::ContextRc::new(&mainloop, None).map_err(|e| e.to_string())?;
    let core = context.connect_fd_rc(fd, None).map_err(|e| e.to_string())?;
    let stream = pw::stream::StreamBox::new(
        &core,
        "chinwag-screen",
        pw::properties::properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| e.to_string())?;

    let data = StreamData { format: Default::default(), slot: slot.clone(), ready: Some(ready) };
    let ml = mainloop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(move |_, d, old, new| {
            tracing::info!(?old, ?new, "screen capture stream state");
            match new {
                pw::stream::StreamState::Error(e) => {
                    tracing::warn!("screen capture error: {e}");
                    d.slot.ended.store(true, Ordering::Relaxed);
                    ml.quit();
                }
                pw::stream::StreamState::Unconnected => {
                    d.slot.ended.store(true, Ordering::Relaxed);
                    ml.quit();
                }
                _ => {}
            }
        })
        .param_changed(|_, d, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if d.format.parse(param).is_ok() {
                let size = d.format.size();
                *crate::lock(&d.slot.size) = (size.width as usize, size.height as usize);
                tracing::info!(
                    format = ?d.format.format(),
                    width = size.width,
                    height = size.height,
                    "screen capture format"
                );
            }
        })
        .process(|stream, d| {
            let Some(mut buffer) = stream.dequeue_buffer() else { return };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else { return };
            let (offset, size, stride) =
                (data.chunk().offset() as usize, data.chunk().size() as usize, data.chunk().stride());
            let (w, h) = (d.format.size().width as usize, d.format.size().height as usize);
            let fmt = d.format.format();
            let rgb_order = fmt == spa::param::video::VideoFormat::RGBx || fmt == spa::param::video::VideoFormat::RGBA;
            let Some(bytes) = data.data() else { return };
            if size == 0 || w == 0 || h == 0 || offset + size > bytes.len() {
                return;
            }
            let stride = if stride > 0 { stride as usize } else { w * 4 };
            if let Some(frame) = copy_frame(&bytes[offset..offset + size], w, h, stride, rgb_order) {
                *crate::lock(&d.slot.latest) = Some(frame);
                if let Some(tx) = d.ready.take() {
                    let _ = tx.send(Ok(()));
                }
            }
        })
        .register()
        .map_err(|e| e.to_string())?;

    use spa::param::video::VideoFormat;
    let format = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        spa::param::ParamType::EnumFormat,
        spa::pod::property!(spa::param::format::FormatProperties::MediaType, Id, spa::param::format::MediaType::Video),
        spa::pod::property!(
            spa::param::format::FormatProperties::MediaSubtype,
            Id,
            spa::param::format::MediaSubtype::Raw
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRx,
            VideoFormat::BGRx,
            VideoFormat::BGRA,
            VideoFormat::RGBx,
            VideoFormat::RGBA
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            spa::utils::Rectangle { width: 1920, height: 1080 },
            spa::utils::Rectangle { width: 1, height: 1 },
            spa::utils::Rectangle { width: 8192, height: 8192 }
        ),
        spa::pod::property!(
            spa::param::format::FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            spa::utils::Fraction { num: 30, denom: 1 },
            spa::utils::Fraction { num: 0, denom: 1 },
            spa::utils::Fraction { num: 240, denom: 1 }
        ),
    );
    let bytes: Vec<u8> = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(format),
    )
    .map_err(|e| format!("{e:?}"))?
    .0
    .into_inner();
    let mut params = [spa::pod::Pod::from_bytes(&bytes).ok_or("bad format pod")?];
    stream
        .connect(
            spa::utils::Direction::Input,
            Some(node),
            pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| e.to_string())?;

    let ml = mainloop.clone();
    let _quit = quit.attach(mainloop.loop_(), move |_| ml.quit());
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::copy_frame;

    #[test]
    fn copies_rows_and_fixes_channel_order() {
        // 2x2 RGBx with an 12-byte stride (4 bytes of padding per row).
        let src = [
            1, 2, 3, 0, 4, 5, 6, 0, 99, 99, 99, 99, //
            7, 8, 9, 0, 10, 11, 12, 0, 99, 99, 99, 99,
        ];
        let f = copy_frame(&src, 2, 2, 12, true).unwrap();
        assert_eq!(f.bgra, vec![3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, 12, 11, 10, 255]);
        assert!(copy_frame(&src[..10], 2, 2, 12, true).is_none());
    }
}
