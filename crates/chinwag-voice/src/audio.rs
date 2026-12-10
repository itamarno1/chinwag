//! Microphone and speaker I/O through cpal (ALSA, which PipeWire and
//! PulseAudio both provide on Linux).
//!
//! Audio moves through two small ring buffers of 48 kHz stereo f32 samples:
//! the mic callback fills `mic` (read by songbird), and received voice is
//! mixed into `play` (drained by the speaker callback).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) const RATE: u32 = 48_000;
/// At most 60 ms of mic audio is buffered, keeping latency low.
const MIC_MAX: usize = (RATE as usize * 2 * 60) / 1000;
/// At most 300 ms of received audio is buffered.
const PLAY_MAX: usize = (RATE as usize * 2 * 300) / 1000;
/// Stream sound (from a stream you watch) starts playing once this much
/// is buffered, which smooths out network jitter.
const EXTRA_PRIME: usize = (RATE as usize * 2 * 60) / 1000;

/// How long the voice gate stays open after the last loud sample.
const VAD_HANGOVER: Duration = Duration::from_millis(400);
/// How fast the level meter falls back after a peak (dB per second).
const METER_FALL_DB_PER_SEC: f32 = 40.0;
/// Lowest level the meter reports.
pub const METER_FLOOR_DB: f32 = -100.0;

pub(crate) struct Shared {
    pub mic: Mutex<VecDeque<f32>>,
    pub play: Mutex<VecDeque<f32>>,
    /// Sound of a stream being watched, mixed in on top of the call.
    pub extra: Mutex<(VecDeque<f32>, bool)>,
    pub muted: AtomicBool,
    pub deaf: AtomicBool,
    /// True while the mic level is above the threshold (plus hangover).
    pub voice_active: AtomicBool,
    /// Voice-activity threshold in dBFS, stored as f32 bits.
    threshold_db: AtomicU32,
    /// Microphone level for the meter (dBFS, f32 bits), with a slow fall-off.
    level_db: AtomicU32,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(threshold_db: f32, muted: bool, deaf: bool) -> Self {
        Self {
            mic: Mutex::new(VecDeque::with_capacity(MIC_MAX * 2)),
            play: Mutex::new(VecDeque::with_capacity(PLAY_MAX * 2)),
            extra: Mutex::new((VecDeque::with_capacity(PLAY_MAX * 2), false)),
            muted: AtomicBool::new(muted),
            deaf: AtomicBool::new(deaf),
            voice_active: AtomicBool::new(false),
            threshold_db: AtomicU32::new(threshold_db.to_bits()),
            level_db: AtomicU32::new(METER_FLOOR_DB.to_bits()),
        }
    }

    pub fn threshold_db(&self) -> f32 {
        f32::from_bits(self.threshold_db.load(Ordering::Relaxed))
    }

    pub fn set_threshold_db(&self, db: f32) {
        self.threshold_db.store(db.to_bits(), Ordering::Relaxed);
    }

    pub fn level_db(&self) -> f32 {
        f32::from_bits(self.level_db.load(Ordering::Relaxed))
    }

    fn set_level_db(&self, db: f32) {
        self.level_db.store(db.to_bits(), Ordering::Relaxed);
    }

    /// Adds stream sound (48 kHz stereo) to be mixed with the call.
    pub fn push_extra(&self, pcm: &[f32]) {
        if self.deaf.load(Ordering::Relaxed) {
            return;
        }
        let mut g = lock(&self.extra);
        g.0.extend(pcm.iter().copied());
        let excess = g.0.len().saturating_sub(PLAY_MAX);
        g.0.drain(..excess & !1);
    }

    /// Takes one stereo frame of stream sound (silence while buffering).
    fn pop_extra(extra: &mut (VecDeque<f32>, bool)) -> (f32, f32) {
        let (buf, primed) = extra;
        if !*primed {
            if buf.len() < EXTRA_PRIME {
                return (0.0, 0.0);
            }
            *primed = true;
        }
        if buf.len() < 2 {
            *primed = false;
            return (0.0, 0.0);
        }
        (buf.pop_front().unwrap_or(0.0), buf.pop_front().unwrap_or(0.0))
    }

    /// Adds received audio (stereo i16) to the playback buffer.
    pub fn push_playback(&self, mixed: &[f32]) {
        if self.deaf.load(Ordering::Relaxed) {
            return;
        }
        let mut play = lock(&self.play);
        play.extend(mixed.iter().copied());
        let excess = play.len().saturating_sub(PLAY_MAX);
        play.drain(..excess);
    }
}

/// Streaming linear resampler for stereo audio.
struct Resampler {
    step: f64,
    pos: f64,
    prev: [f32; 2],
}

impl Resampler {
    fn new(from: u32, to: u32) -> Self {
        Self { step: from as f64 / to as f64, pos: 0.0, prev: [0.0; 2] }
    }

    fn process(&mut self, input: &[[f32; 2]], out: &mut Vec<f32>) {
        let n = input.len();
        if n == 0 {
            return;
        }
        let at = |i: usize| if i == 0 { self.prev } else { input[i - 1] };
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let frac = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            out.push(a[0] + (b[0] - a[0]) * frac);
            out.push(a[1] + (b[1] - a[1]) * frac);
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = input[n - 1];
    }
}

/// An audio device as shown in the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Stable ID to save in the config, e.g. `alsa:pipewire`.
    pub id: String,
    /// Human-readable name.
    pub name: String,
}

/// The host for the system default devices: ALSA, which PipeWire and
/// PulseAudio both serve on desktop Linux.
fn default_host() -> cpal::Host {
    cpal::host_from_id(cpal::HostId::Alsa).unwrap_or_else(|_| cpal::default_host())
}

/// The PipeWire host, if PipeWire is running.
fn pipewire_host() -> Option<cpal::Host> {
    if !cpal::available_hosts().contains(&cpal::HostId::PipeWire) {
        return None;
    }
    cpal::host_from_id(cpal::HostId::PipeWire).ok()
}

/// Lists microphones and speakers: PipeWire's sources and sinks when
/// PipeWire runs, otherwise ALSA devices (minus surround/digital variants).
pub fn list_devices() -> (Vec<DeviceInfo>, Vec<DeviceInfo>) {
    let (host, pipewire) = match pipewire_host() {
        Some(h) => (h, true),
        None => (default_host(), false),
    };
    let Ok(devices) = host.devices() else { return (Vec::new(), Vec::new()) };
    let (mut inputs, mut outputs, mut monitors) = (Vec::new(), Vec::new(), Vec::new());
    for d in devices {
        let Ok(id) = d.id() else { continue };
        let id = id.to_string();
        let raw = id.split_once(':').map_or(id.as_str(), |(_, r)| r);
        let skip: &[&str] = if pipewire {
            // Pseudo-devices that follow the default; "System default" covers them.
            &["sink_default", "input_default", "output_default"]
        } else {
            &["surround", "iec958", "dmix", "dsnoop", "front:", "rear:", "center_lfe", "side:", "null"]
        };
        if skip.iter().any(|p| raw.starts_with(p)) {
            continue;
        }
        let desc = d.description().ok();
        let name = desc.as_ref().map_or_else(|| raw.to_string(), |x| x.name().to_string());
        if !pipewire {
            let info = DeviceInfo { id, name };
            if d.supports_input() {
                inputs.push(info.clone());
            }
            if d.supports_output() {
                outputs.push(info);
            }
            continue;
        }
        // PipeWire: sinks show up as duplex (their monitor can be recorded),
        // sources as input, and other apps' streams as input or output.
        let direction = desc.as_ref().map(|x| x.direction());
        let has_driver = desc.as_ref().is_some_and(|x| x.driver().is_some());
        match direction {
            Some(cpal::DeviceDirection::Duplex) => {
                outputs.push(DeviceInfo { id: id.clone(), name: name.clone() });
                monitors.push(DeviceInfo { id, name: format!("Monitor of {name}") });
            }
            // App streams are usually named after the app ("firefox"); real
            // sources have a driver or a structured name ("bluez_input.…").
            Some(cpal::DeviceDirection::Input) if has_driver || raw.contains(['.', ':']) => {
                inputs.push(DeviceInfo { id, name });
            }
            _ => {}
        }
    }
    inputs.extend(monitors);
    (inputs, outputs)
}

/// Finds a device by saved ID (or, failing that, by name). `None` = default.
fn pick_device(wanted: Option<&str>, input: bool) -> (Option<cpal::Device>, Option<String>) {
    let alsa = default_host();
    let default = || if input { alsa.default_input_device() } else { alsa.default_output_device() };
    let Some(wanted) = wanted.map(str::trim).filter(|w| !w.is_empty()) else { return (default(), None) };
    let host = match wanted.parse::<cpal::DeviceId>().map(|id| id.host()) {
        Ok(cpal::HostId::PipeWire) => pipewire_host(),
        Ok(_) => Some(default_host()),
        // A bare name: look on PipeWire first, as `list_devices` does.
        Err(_) => pipewire_host().or_else(|| Some(default_host())),
    };
    let found = host.as_ref().and_then(|h| h.devices().ok()).and_then(|mut it| {
        it.find(|d| {
            let side_ok = if input { d.supports_input() } else { d.supports_output() };
            side_ok
                && (d.id().is_ok_and(|id| id.to_string() == wanted)
                    || d.description().is_ok_and(|x| x.name().eq_ignore_ascii_case(wanted)))
        })
    });
    match found {
        Some(d) => (Some(d), None),
        None => {
            let what = if input { "Microphone" } else { "Speakers" };
            (default(), Some(format!("{what} \"{wanted}\" not found; using the default")))
        }
    }
}

/// Which devices to open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceChoice {
    /// Device ID or name for the microphone; `None` = system default.
    pub input: Option<String>,
    /// Device ID or name for the speakers; `None` = system default.
    pub output: Option<String>,
}

/// Owns the cpal streams on a dedicated thread (cpal streams aren't `Send`).
pub(crate) struct AudioIo {
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for AudioIo {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl AudioIo {
    /// Opens the mic and (if `with_output`) the speakers. Problems with one
    /// side are reported through `problem` and don't stop the other.
    pub fn start(
        shared: Arc<Shared>,
        devices: DeviceChoice,
        with_output: bool,
        problem: impl Fn(String) + Send + Sync + 'static,
    ) -> Result<Self, String> {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let problem = Arc::new(problem);
        let thread = std::thread::Builder::new()
            .name("chinwag-audio".into())
            .spawn(move || {
                let p = problem.clone();
                let (in_dev, warn) = pick_device(devices.input.as_deref(), true);
                if let Some(w) = warn {
                    p(w);
                }
                let input = match in_dev {
                    Some(d) => {
                        build_input(&d, shared.clone(), p.clone()).map_err(|e| p(format!("Microphone: {e}"))).ok()
                    }
                    None => {
                        p("No microphone found; you can listen but not talk.".into());
                        None
                    }
                };
                let (out_dev, warn) =
                    if with_output { pick_device(devices.output.as_deref(), false) } else { (None, None) };
                if let Some(w) = warn {
                    p(w);
                }
                let output = match out_dev {
                    _ if !with_output => None,
                    Some(d) => {
                        build_output(&d, shared.clone(), p.clone()).map_err(|e| p(format!("Speakers: {e}"))).ok()
                    }
                    None => {
                        p("No speakers found; you won't hear anyone.".into());
                        None
                    }
                };
                if input.is_none() && (output.is_none() || !with_output) {
                    let _ = ready_tx.send(Err("no usable audio devices".into()));
                    return;
                }
                for s in input.iter().chain(output.iter()) {
                    if let Err(e) = s.play() {
                        p(format!("Could not start audio: {e}"));
                    }
                }
                let _ = ready_tx.send(Ok(()));
                // Keep the streams alive until the session ends.
                let _ = stop_rx.recv();
            })
            .map_err(|e| e.to_string())?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => Ok(Self { stop: Some(stop_tx), thread: Some(thread) }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("audio setup timed out".into()),
        }
    }
}

/// The audio streams of a call or mic test, which can be reopened on other
/// devices while running.
pub(crate) struct AudioSlot {
    shared: Arc<Shared>,
    io: Arc<Mutex<Option<AudioIo>>>,
    generation: Arc<AtomicU64>,
    with_output: bool,
    problem: Arc<dyn Fn(String) + Send + Sync>,
}

impl AudioSlot {
    pub fn new(
        shared: Arc<Shared>,
        io: Option<AudioIo>,
        with_output: bool,
        problem: Arc<dyn Fn(String) + Send + Sync>,
    ) -> Self {
        Self { shared, io: Arc::new(Mutex::new(io)), generation: Arc::new(AtomicU64::new(0)), with_output, problem }
    }

    /// Reopens the streams on other devices, in the background.
    pub fn reopen(&self, devices: DeviceChoice) {
        let gen_now = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (shared, io, generation, with_output, problem) =
            (self.shared.clone(), self.io.clone(), self.generation.clone(), self.with_output, self.problem.clone());
        let spawned = std::thread::Builder::new().name("chinwag-audio-reopen".into()).spawn(move || {
            // Close the old streams first: some devices can only be opened once.
            drop(lock(&io).take());
            let p = problem.clone();
            let new = AudioIo::start(shared, devices, with_output, move |m| p(m));
            match new {
                Ok(a) if generation.load(Ordering::SeqCst) == gen_now => *lock(&io) = Some(a),
                Ok(_) => {}
                Err(e) => problem(format!("Audio unavailable: {e}")),
            }
        });
        if let Err(e) = spawned {
            (self.problem)(format!("Could not restart audio: {e}"));
        }
    }
}

/// Opens just the microphone to show its level (for the settings screen).
/// Nothing is sent anywhere.
pub struct MicTest {
    shared: Arc<Shared>,
    slot: AudioSlot,
    problem: Arc<Mutex<Option<String>>>,
}

impl MicTest {
    /// Starts in the background; check `problem()` for errors.
    pub fn start(device: Option<String>, threshold_db: f32) -> Self {
        let shared = Arc::new(Shared::new(threshold_db, true, true));
        let problem: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let pr = problem.clone();
        let slot = AudioSlot::new(
            shared.clone(),
            None,
            false,
            Arc::new(move |m: String| {
                tracing::warn!("mic test: {m}");
                *lock(&pr) = Some(m);
            }),
        );
        slot.reopen(DeviceChoice { input: device, output: None });
        Self { shared, slot, problem }
    }

    /// Switches to another microphone.
    pub fn set_device(&self, device: Option<String>) {
        *lock(&self.problem) = None;
        self.shared.set_level_db(METER_FLOOR_DB);
        self.slot.reopen(DeviceChoice { input: device, output: None });
    }

    pub fn set_threshold_db(&self, db: f32) {
        self.shared.set_threshold_db(db);
    }

    /// Current level in dBFS (with a slow fall-off, for drawing a meter).
    pub fn level_db(&self) -> f32 {
        self.shared.level_db()
    }

    /// Whether this level would open the voice gate (with hangover).
    pub fn voice_active(&self) -> bool {
        self.shared.voice_active.load(Ordering::Relaxed)
    }

    pub fn problem(&self) -> Option<String> {
        lock(&self.problem).clone()
    }
}

fn build_input(
    dev: &cpal::Device,
    shared: Arc<Shared>,
    problem: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<cpal::Stream, String> {
    let def = dev.default_input_config().map_err(|e| e.to_string())?;
    let channels = def.channels().max(1) as usize;
    let try_rate = |rate: u32| {
        let shared = shared.clone();
        let problem = problem.clone();
        let mut resampler = (rate != RATE).then(|| Resampler::new(rate, RATE));
        let mut frames: Vec<[f32; 2]> = Vec::new();
        let mut out: Vec<f32> = Vec::new();
        let mut last_voice: Option<Instant> = None;
        let mut meter = (METER_FLOOR_DB, Instant::now());
        dev.build_input_stream::<f32, _, _>(
            StreamConfig { channels: channels as u16, sample_rate: rate, buffer_size: BufferSize::Default },
            move |data: &[f32], _| {
                frames.clear();
                frames.extend(data.chunks(channels).map(|f| [f[0], *f.get(1).unwrap_or(&f[0])]));
                // Voice-activity gate on the raw level.
                let energy: f32 = frames.iter().map(|f| (f[0] * f[0] + f[1] * f[1]) * 0.5).sum();
                let rms = (energy / frames.len().max(1) as f32).sqrt();
                let db = 20.0 * (rms + 1e-9).log10();
                let now = Instant::now();
                if db > shared.threshold_db() {
                    last_voice = Some(now);
                }
                let active = last_voice.is_some_and(|t| now.duration_since(t) < VAD_HANGOVER);
                shared.voice_active.store(active, Ordering::Relaxed);
                // Meter: jump up to peaks, fall back slowly.
                let fallen = meter.0 - METER_FALL_DB_PER_SEC * now.duration_since(meter.1).as_secs_f32();
                meter = (db.max(fallen).max(METER_FLOOR_DB), now);
                shared.set_level_db(meter.0);

                out.clear();
                match resampler.as_mut() {
                    Some(r) => r.process(&frames, &mut out),
                    None => out.extend(frames.iter().flatten()),
                }
                let mut mic = lock(&shared.mic);
                mic.extend(out.iter().copied());
                let excess = mic.len().saturating_sub(MIC_MAX);
                mic.drain(..excess);
            },
            move |e| problem(format!("Microphone error: {e}")),
            None,
        )
    };
    try_rate(RATE).or_else(|_| try_rate(def.sample_rate())).map_err(|e| e.to_string())
}

fn build_output(
    dev: &cpal::Device,
    shared: Arc<Shared>,
    problem: Arc<dyn Fn(String) + Send + Sync>,
) -> Result<cpal::Stream, String> {
    let def = dev.default_output_config().map_err(|e| e.to_string())?;
    let channels = def.channels().max(1) as usize;
    let p = problem.clone();
    dev.build_output_stream::<f32, _, _>(
        StreamConfig { channels: channels as u16, sample_rate: RATE, buffer_size: BufferSize::Default },
        move |data: &mut [f32], _| {
            let mut play = lock(&shared.play);
            let mut extra = lock(&shared.extra);
            let deaf = shared.deaf.load(Ordering::Relaxed);
            if deaf {
                play.clear();
                extra.0.clear();
            }
            for frame in data.chunks_mut(channels) {
                let (l, r) = if play.len() >= 2 {
                    (play.pop_front().unwrap_or(0.0), play.pop_front().unwrap_or(0.0))
                } else {
                    (0.0, 0.0)
                };
                let (el, er) = Shared::pop_extra(&mut extra);
                let (l, r) = ((l + el).clamp(-1.0, 1.0), (r + er).clamp(-1.0, 1.0));
                for (i, s) in frame.iter_mut().enumerate() {
                    *s = match i {
                        0 => l,
                        1 => r,
                        _ => (l + r) * 0.5,
                    };
                }
            }
        },
        move |e| p(format!("Speaker error: {e}")),
        None,
    )
    .map_err(|e| format!("{e} (chinwag needs a device that accepts 48 kHz audio)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Prints this machine's devices; run with `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_list_devices() {
        let (inputs, outputs) = list_devices();
        println!("inputs: {inputs:#?}\noutputs: {outputs:#?}");
    }

    #[test]
    fn resampler_keeps_length_ratio() {
        let mut r = Resampler::new(44_100, 48_000);
        let mut out = Vec::new();
        let input = vec![[0.5f32, -0.5]; 441];
        for _ in 0..100 {
            r.process(&input, &mut out);
        }
        let frames = out.len() / 2;
        // 1 second of 44.1 kHz becomes about 1 second of 48 kHz.
        assert!((47_990..=48_010).contains(&frames), "{frames}");
        assert!(out.iter().skip(4).all(|s| (s.abs() - 0.5).abs() < 1e-6));
    }

    #[test]
    fn stream_sound_buffers_before_playing() {
        let s = Shared::new(-50.0, false, false);
        s.push_extra(&vec![0.5; EXTRA_PRIME - 2]);
        let mut g = lock(&s.extra);
        assert_eq!(Shared::pop_extra(&mut g), (0.0, 0.0), "still buffering");
        g.0.extend([0.5, 0.5]);
        assert_eq!(Shared::pop_extra(&mut g), (0.5, 0.5));
        g.0.clear();
        assert_eq!(Shared::pop_extra(&mut g), (0.0, 0.0));
        assert!(!g.1, "an underrun buffers again");
        drop(g);
        s.deaf.store(true, Ordering::Relaxed);
        s.push_extra(&[0.1; 100]);
        assert!(lock(&s.extra).0.is_empty(), "deafened: no stream sound");
    }

    #[test]
    fn playback_buffer_is_bounded_and_respects_deafen() {
        let s = Shared::new(-50.0, false, false);
        s.push_playback(&vec![0.1; PLAY_MAX * 3]);
        assert_eq!(lock(&s.play).len(), PLAY_MAX);
        lock(&s.play).clear();
        s.deaf.store(true, Ordering::Relaxed);
        s.push_playback(&[0.1; 100]);
        assert!(lock(&s.play).is_empty());
    }
}
