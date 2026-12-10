//! Go Live (screen sharing) sender for chinwag.
//!
//! After the main gateway creates a stream (`Client::create_stream`) and
//! Discord answers with the stream server, [`StreamSession::start`] opens the
//! stream's own voice-gateway connection, negotiates DAVE end-to-end
//! encryption and sends H.264 video from a [`FrameSource`].

mod encoder;
mod gateway;
mod media;
pub mod rtp;
pub mod source;

pub use source::{Frame, FrameSource, TestPattern};

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Details from STREAM_CREATE / STREAM_SERVER_UPDATE.
#[derive(Clone)]
pub struct StreamInfo {
    pub rtc_server_id: u64,
    pub user_id: u64,
    /// The main gateway session ID.
    pub session_id: String,
    pub endpoint: String,
    pub token: String,
    pub user_agent: String,
}

#[derive(Debug, Clone, Copy)]
pub struct StreamSettings {
    pub max_width: usize,
    pub max_height: usize,
    pub fps: u32,
    pub bitrate_bps: u32,
}

impl Default for StreamSettings {
    /// 720p30, Discord's limit without Nitro.
    fn default() -> Self {
        Self { max_width: 1280, max_height: 720, fps: 30, bitrate_bps: 2_500_000 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// The stream connection is up; video starts once E2EE is ready.
    Connected {
        width: usize,
        height: usize,
    },
    /// The first video frame was sent.
    Live,
    Ended,
    Failed(String),
}

pub(crate) enum Command {
    Pause(bool),
    Stop,
}

#[derive(Default)]
pub(crate) struct Dave {
    pub session: Option<davey::DaveSession>,
    pub version: u16,
    pub pending: HashMap<u16, u16>,
    pub users: HashSet<u64>,
}

pub(crate) struct Shared {
    pub stop: AtomicBool,
    pub paused: AtomicBool,
    pub keyframe: AtomicBool,
    pub keyframe_interval_ms: AtomicU32,
    pub dave: Mutex<Dave>,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A running Go Live stream. Dropping it stops the stream connection (the
/// caller should also send `Client::delete_stream`).
pub struct StreamSession {
    shared: Arc<Shared>,
    cmds: mpsc::UnboundedSender<Command>,
    _task: JoinHandle<()>,
}

impl StreamSession {
    pub fn start(
        info: StreamInfo,
        settings: StreamSettings,
        source: Box<dyn FrameSource>,
    ) -> (StreamSession, mpsc::UnboundedReceiver<StreamEvent>) {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            keyframe_interval_ms: AtomicU32::new(5_000),
            dave: Mutex::new(Dave::default()),
        });
        let (etx, erx) = mpsc::unbounded_channel();
        let (ctx, crx) = mpsc::unbounded_channel();
        let task = tokio::spawn(gateway::run(info, settings, shared.clone(), source, etx, crx));
        (StreamSession { shared, cmds: ctx, _task: task }, erx)
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmds.send(Command::Pause(paused));
    }

    pub fn stop(&self) {
        let _ = self.cmds.send(Command::Stop);
    }
}

impl Drop for StreamSession {
    fn drop(&mut self) {
        let _ = self.cmds.send(Command::Stop);
        self.shared.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}
