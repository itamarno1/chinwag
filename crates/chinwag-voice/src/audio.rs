//! Microphone and speaker I/O through cpal (ALSA, which PipeWire and
//! PulseAudio both provide on Linux).
//!
//! Audio moves through two small ring buffers of 48 kHz stereo f32 samples:
//! the mic callback fills `mic` (read by songbird), and received voice is
//! mixed into `play` (drained by the speaker callback).

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{BufferSize, StreamConfig};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub(crate) const RATE: u32 = 48_000;
/// At most 60 ms of mic audio is buffered, keeping latency low.
const MIC_MAX: usize = (RATE as usize * 2 * 60) / 1000;
/// At most 300 ms of received audio is buffered.
const PLAY_MAX: usize = (RATE as usize * 2 * 300) / 1000;
/// How long the voice gate stays open after the last loud sample.
const VAD_HANGOVER: Duration = Duration::from_millis(400);

pub(crate) struct Shared {
    pub mic: Mutex<VecDeque<f32>>,
    pub play: Mutex<VecDeque<f32>>,
    pub muted: AtomicBool,
    pub deaf: AtomicBool,
    /// True while the mic level is above the threshold (plus hangover).
    pub voice_active: AtomicBool,
    /// Voice-activity threshold in dBFS, stored as f32 bits.
    threshold_db: AtomicU32,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(threshold_db: f32, muted: bool, deaf: bool) -> Self {
        Self {
            mic: Mutex::new(VecDeque::with_capacity(MIC_MAX * 2)),
            play: Mutex::new(VecDeque::with_capacity(PLAY_MAX * 2)),
            muted: AtomicBool::new(muted),
            deaf: AtomicBool::new(deaf),
            voice_active: AtomicBool::new(false),
            threshold_db: AtomicU32::new(threshold_db.to_bits()),
        }
    }

    pub fn threshold_db(&self) -> f32 {
        f32::from_bits(self.threshold_db.load(Ordering::Relaxed))
    }

    pub fn set_threshold_db(&self, db: f32) {
        self.threshold_db.store(db.to_bits(), Ordering::Relaxed);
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
    /// Opens the default mic and speakers. Problems with one side are
    /// reported through `problem` and don't stop the other.
    pub fn start(shared: Arc<Shared>, problem: impl Fn(String) + Send + Sync + 'static) -> Result<Self, String> {
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let problem = Arc::new(problem);
        let thread = std::thread::Builder::new()
            .name("chinwag-audio".into())
            .spawn(move || {
                let host = cpal::default_host();
                let p = problem.clone();
                let input = match host.default_input_device() {
                    Some(d) => {
                        build_input(&d, shared.clone(), p.clone()).map_err(|e| p(format!("Microphone: {e}"))).ok()
                    }
                    None => {
                        p("No microphone found; you can listen but not talk.".into());
                        None
                    }
                };
                let output = match host.default_output_device() {
                    Some(d) => {
                        build_output(&d, shared.clone(), p.clone()).map_err(|e| p(format!("Speakers: {e}"))).ok()
                    }
                    None => {
                        p("No speakers found; you won't hear anyone.".into());
                        None
                    }
                };
                if input.is_none() && output.is_none() {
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
            let deaf = shared.deaf.load(Ordering::Relaxed);
            if deaf {
                play.clear();
            }
            for frame in data.chunks_mut(channels) {
                let (l, r) = if play.len() >= 2 {
                    (play.pop_front().unwrap_or(0.0), play.pop_front().unwrap_or(0.0))
                } else {
                    (0.0, 0.0)
                };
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
