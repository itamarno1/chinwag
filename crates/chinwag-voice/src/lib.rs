//! Voice for chinwag: connects to a Discord voice channel with songbird
//! (voice gateway, UDP, transport encryption, DAVE end-to-end encryption and
//! Opus), captures the microphone and plays everyone else through cpal.
//!
//! The main gateway handshake (joining the channel, receiving the voice
//! server) happens in `chinwag-core`; this crate starts once those details
//! are known.

mod audio;
mod mic;

use async_trait::async_trait;
use audio::{AudioIo, Shared};
use songbird::driver::{Channels, DecodeConfig, DecodeMode, SampleRate};
use songbird::events::context_data::DisconnectData;
use songbird::id::{ChannelId, GuildId, UserId};
use songbird::input::RawAdapter;
use songbird::{Config, ConnectionInfo, CoreEvent, Driver, Event, EventContext, EventHandler};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Level (dBFS) above which someone else's audio counts as speaking.
const REMOTE_SPEAKING_DB: f32 = -55.0;
const SPEAKING_HANGOVER: Duration = Duration::from_millis(300);

/// Everything needed to open the voice connection.
#[derive(Clone)]
pub struct ConnectInfo {
    /// Guild ID (or private channel ID for calls).
    pub server_id: u64,
    pub channel_id: u64,
    pub user_id: u64,
    /// The main gateway session ID.
    pub session_id: String,
    pub endpoint: String,
    pub token: String,
}

#[derive(Debug, Clone, Copy)]
pub struct VoiceSettings {
    /// Microphone level (dBFS) that opens the voice gate.
    pub threshold_db: f32,
    pub muted: bool,
    pub deaf: bool,
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self { threshold_db: -50.0, muted: false, deaf: false }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceEvent {
    Connected,
    /// The voice connection ended (songbird already retried).
    Disconnected(String),
    /// Another user started or stopped speaking.
    Speaking {
        user_id: u64,
        speaking: bool,
    },
    /// Whether we are currently transmitting.
    SelfSpeaking(bool),
    /// Microphone or speaker trouble; the call itself continues.
    AudioProblem(String),
}

#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    #[error("invalid voice connection details")]
    InvalidIds,
    #[error("could not connect to voice: {0}")]
    Connect(String),
    #[error("connecting to voice timed out")]
    Timeout,
}

/// A live voice connection. Dropping it leaves the voice server (the caller
/// still has to tell the main gateway, see `Client::update_voice_state`).
pub struct VoiceSession {
    driver: Arc<tokio::sync::Mutex<Driver>>,
    shared: Arc<Shared>,
    gate: JoinHandle<()>,
    _audio: Option<AudioIo>,
}

impl Drop for VoiceSession {
    fn drop(&mut self) {
        self.gate.abort();
        if let Ok(mut d) = self.driver.try_lock() {
            d.leave();
        }
    }
}

impl VoiceSession {
    pub async fn connect(
        info: ConnectInfo,
        settings: VoiceSettings,
    ) -> Result<(VoiceSession, mpsc::UnboundedReceiver<VoiceEvent>), VoiceError> {
        let nz = |v: u64| NonZeroU64::new(v).ok_or(VoiceError::InvalidIds);
        let conn = ConnectionInfo {
            channel_id: ChannelId(nz(info.channel_id)?),
            endpoint: info.endpoint.clone(),
            guild_id: GuildId(nz(info.server_id)?),
            session_id: info.session_id.clone(),
            token: info.token.clone(),
            user_id: UserId(nz(info.user_id)?),
        };

        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::new(settings.threshold_db, settings.muted, settings.deaf));

        let problem_tx = tx.clone();
        let audio = match AudioIo::start(shared.clone(), move |p| {
            tracing::warn!("audio: {p}");
            let _ = problem_tx.send(VoiceEvent::AudioProblem(p));
        }) {
            Ok(a) => Some(a),
            Err(e) => {
                let _ = tx.send(VoiceEvent::AudioProblem(format!("Audio unavailable: {e}")));
                None
            }
        };

        let config =
            Config::default().decode_mode(DecodeMode::Decode(DecodeConfig::new(Channels::Stereo, SampleRate::Hz48000)));
        let mut driver = Driver::new(config);
        let handler =
            Handler { tx: tx.clone(), shared: shared.clone(), state: Arc::new(Mutex::new(RecvState::default())) };
        for ev in [
            CoreEvent::DriverConnect,
            CoreEvent::DriverReconnect,
            CoreEvent::DriverDisconnect,
            CoreEvent::SpeakingStateUpdate,
            CoreEvent::ClientDisconnect,
            CoreEvent::VoiceTick,
        ] {
            driver.add_global_event(Event::Core(ev), handler.clone());
        }

        match tokio::time::timeout(Duration::from_secs(20), driver.connect(conn)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(VoiceError::Connect(e.to_string())),
            Err(_) => return Err(VoiceError::Timeout),
        }
        // Transmit only while the voice gate is open (see `gate` below).
        driver.mute(true);
        driver.play_input(RawAdapter::new(mic::MicSource::new(shared.clone()), audio::RATE, 2).into());

        let driver = Arc::new(tokio::sync::Mutex::new(driver));
        let gate = tokio::spawn(run_gate(driver.clone(), shared.clone(), tx));
        Ok((VoiceSession { driver, shared, gate, _audio: audio }, rx))
    }

    pub fn set_mute(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_deaf(&self, deaf: bool) {
        self.shared.deaf.store(deaf, Ordering::Relaxed);
        if deaf {
            audio::lock(&self.shared.play).clear();
        }
    }

    /// Microphone level (dBFS) that opens the voice gate.
    pub fn set_threshold_db(&self, db: f32) {
        self.shared.set_threshold_db(db);
    }

    pub async fn leave(self) {
        self.driver.lock().await.leave();
    }
}

/// Unmutes the driver while we should be transmitting.
async fn run_gate(driver: Arc<tokio::sync::Mutex<Driver>>, shared: Arc<Shared>, tx: mpsc::UnboundedSender<VoiceEvent>) {
    let mut tick = tokio::time::interval(Duration::from_millis(20));
    let mut transmitting = false;
    loop {
        tick.tick().await;
        let want = !shared.muted.load(Ordering::Relaxed)
            && !shared.deaf.load(Ordering::Relaxed)
            && shared.voice_active.load(Ordering::Relaxed);
        if want != transmitting {
            transmitting = want;
            driver.lock().await.mute(!want);
            let _ = tx.send(VoiceEvent::SelfSpeaking(want));
        }
    }
}

#[derive(Default)]
struct RecvState {
    ssrc_user: HashMap<u32, u64>,
    last_loud: HashMap<u32, Instant>,
    speaking: HashSet<u64>,
    mix: Vec<f32>,
}

#[derive(Clone)]
struct Handler {
    tx: mpsc::UnboundedSender<VoiceEvent>,
    shared: Arc<Shared>,
    state: Arc<Mutex<RecvState>>,
}

fn describe(d: &DisconnectData<'_>) -> String {
    match &d.reason {
        Some(r) => format!("{r:?}"),
        None => "connection closed".into(),
    }
}

#[async_trait]
impl EventHandler for Handler {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        match ctx {
            EventContext::DriverConnect(_) | EventContext::DriverReconnect(_) => {
                let _ = self.tx.send(VoiceEvent::Connected);
            }
            EventContext::DriverDisconnect(d) => {
                tracing::warn!("voice disconnected: {:?} {:?}", d.kind, d.reason);
                let _ = self.tx.send(VoiceEvent::Disconnected(describe(d)));
            }
            EventContext::SpeakingStateUpdate(s) => {
                if let Some(u) = s.user_id {
                    audio::lock(&self.state).ssrc_user.insert(s.ssrc, u.0);
                }
            }
            EventContext::ClientDisconnect(c) => {
                let mut st = audio::lock(&self.state);
                st.ssrc_user.retain(|_, u| *u != c.user_id.0);
                if st.speaking.remove(&c.user_id.0) {
                    let _ = self.tx.send(VoiceEvent::Speaking { user_id: c.user_id.0, speaking: false });
                }
            }
            EventContext::VoiceTick(tick) => {
                let mut st = audio::lock(&self.state);
                let st = &mut *st;
                let now = Instant::now();
                st.mix.clear();
                for (ssrc, data) in &tick.speaking {
                    let Some(pcm) = data.decoded_voice.as_ref().filter(|p| !p.is_empty()) else { continue };
                    if st.mix.len() < pcm.len() {
                        st.mix.resize(pcm.len(), 0.0);
                    }
                    let mut energy = 0.0f32;
                    for (m, s) in st.mix.iter_mut().zip(pcm) {
                        let v = *s as f32 / 32768.0;
                        *m += v;
                        energy += v * v;
                    }
                    let db = 20.0 * ((energy / pcm.len() as f32).sqrt() + 1e-9).log10();
                    if db > REMOTE_SPEAKING_DB {
                        st.last_loud.insert(*ssrc, now);
                    }
                }
                if !st.mix.is_empty() {
                    for m in st.mix.iter_mut() {
                        *m = m.clamp(-1.0, 1.0);
                    }
                    self.shared.push_playback(&st.mix);
                }
                let active: HashSet<u64> = st
                    .last_loud
                    .iter()
                    .filter(|(_, t)| now.duration_since(**t) < SPEAKING_HANGOVER)
                    .filter_map(|(ssrc, _)| st.ssrc_user.get(ssrc).copied())
                    .collect();
                for u in active.difference(&st.speaking) {
                    let _ = self.tx.send(VoiceEvent::Speaking { user_id: *u, speaking: true });
                }
                for u in st.speaking.difference(&active) {
                    let _ = self.tx.send(VoiceEvent::Speaking { user_id: *u, speaking: false });
                }
                st.speaking = active;
                st.last_loud.retain(|_, t| now.duration_since(*t) < Duration::from_secs(2));
            }
            _ => {}
        }
        None
    }
}
