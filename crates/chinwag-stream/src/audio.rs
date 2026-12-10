//! Stream audio: where it comes from and the buffer between the capture
//! thread and the sender. The sender takes one 20 ms frame (48 kHz stereo
//! f32) at a time and encodes it as Opus.

use std::collections::VecDeque;
use std::sync::Mutex;

pub const RATE: u32 = 48_000;
/// Samples in one 20 ms stereo frame.
pub const FRAME_SAMPLES: usize = 960 * 2;

/// Something that produces stream audio. Called every 20 ms from the
/// sending thread; must not block.
pub trait AudioSource: Send + 'static {
    /// Fills `out` (`FRAME_SAMPLES` interleaved stereo samples) and returns
    /// true, or returns false when there is no audio right now.
    fn read(&mut self, out: &mut [f32]) -> bool;
    /// A problem worth telling the user about (e.g. capture stopped).
    fn problem(&self) -> Option<String> {
        None
    }
}

/// Start sending once this much audio is buffered (absorbs jitter).
const PREBUFFER: usize = FRAME_SAMPLES * 2;
/// More than this means we've fallen behind: drop down to `TRIM_TO`.
const MAX_BUFFER: usize = FRAME_SAMPLES * 8;
const TRIM_TO: usize = FRAME_SAMPLES * 3;

/// Captured audio waiting to be sent.
#[derive(Default)]
pub struct AudioRing {
    inner: Mutex<(VecDeque<f32>, bool)>,
}

impl AudioRing {
    pub fn push(&self, samples: &[f32]) {
        let mut g = crate::lock(&self.inner);
        let buf = &mut g.0;
        buf.extend(samples.iter().copied());
        if buf.len() > MAX_BUFFER {
            let excess = (buf.len() - TRIM_TO) & !1;
            buf.drain(..excess);
        }
    }

    /// Takes one frame, after an initial prebuffer. An underrun waits for
    /// the prebuffer again.
    pub fn pop_frame(&self, out: &mut [f32]) -> bool {
        let mut g = crate::lock(&self.inner);
        let (buf, primed) = &mut *g;
        if !*primed {
            if buf.len() < PREBUFFER {
                return false;
            }
            *primed = true;
        }
        if buf.len() < out.len() {
            *primed = false;
            return false;
        }
        let n = out.len();
        for (o, s) in out.iter_mut().zip(buf.drain(..n)) {
            *o = s;
        }
        true
    }
}

/// Short beeps (alternating 440 and 660 Hz, 300 ms every second) so a
/// viewer can hear that stream audio works without sharing anything real.
pub struct TestTone {
    n: u64,
}

impl TestTone {
    pub fn new() -> Self {
        Self { n: 0 }
    }
}

impl Default for TestTone {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSource for TestTone {
    fn read(&mut self, out: &mut [f32]) -> bool {
        for frame in out.chunks_mut(2) {
            let t = self.n % RATE as u64;
            let second = self.n / RATE as u64;
            let freq = if second.is_multiple_of(2) { 440.0 } else { 660.0 };
            let v = if t < RATE as u64 * 3 / 10 {
                (self.n as f32 * freq * std::f32::consts::TAU / RATE as f32).sin() * 0.2
            } else {
                0.0
            };
            frame.fill(v);
            self.n += 1;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_prebuffers_trims_and_recovers_from_underrun() {
        let r = AudioRing::default();
        let mut out = vec![0.0; FRAME_SAMPLES];
        r.push(&vec![0.5; FRAME_SAMPLES]);
        assert!(!r.pop_frame(&mut out), "waits for the prebuffer");
        r.push(&vec![0.5; FRAME_SAMPLES]);
        assert!(r.pop_frame(&mut out));
        assert!(r.pop_frame(&mut out));
        assert!(!r.pop_frame(&mut out), "underrun");
        r.push(&vec![0.1; FRAME_SAMPLES]);
        assert!(!r.pop_frame(&mut out), "prebuffers again after an underrun");
        r.push(&vec![0.1; MAX_BUFFER * 2]);
        assert_eq!(crate::lock(&r.inner).0.len(), TRIM_TO);
    }

    #[test]
    fn tone_beeps_then_stays_quiet() {
        let mut t = TestTone::new();
        let mut out = vec![0.0; FRAME_SAMPLES];
        assert!(t.read(&mut out));
        assert!(out.iter().any(|s| s.abs() > 0.1));
        for _ in 0..20 {
            t.read(&mut out);
        }
        assert!(out.iter().all(|s| *s == 0.0), "silent after 300 ms");
    }
}
