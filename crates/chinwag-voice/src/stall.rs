//! Detects calls that are stuck: Discord says someone is talking (a
//! SPEAKING update on the voice gateway), but none of their audio packets
//! make it through. With DAVE this happens after some joins; the only fix
//! is to leave and rejoin (songbird issue #310).
//!
//! Each "started speaking" signal is checked once: if any audio from that
//! SSRC arrives within `STALL_AFTER`, the signal is satisfied. This works
//! whether a client sends SPEAKING once per call or once per sentence.

use std::collections::HashMap;
use std::time::{Duration, Instant};

pub(crate) const STALL_AFTER: Duration = Duration::from_secs(6);

#[derive(Default)]
pub(crate) struct StallDetector {
    /// SSRCs that started speaking and haven't delivered audio since.
    waiting: HashMap<u32, Instant>,
}

impl StallDetector {
    /// A SPEAKING update: `on` when the microphone flag is set.
    pub fn signal(&mut self, ssrc: u32, on: bool, now: Instant) {
        if on {
            // Keep the oldest unsatisfied signal so repeats can't postpone it.
            self.waiting.entry(ssrc).or_insert(now);
        } else {
            self.waiting.remove(&ssrc);
        }
    }

    /// An audio packet from this SSRC was received and decrypted.
    pub fn audio(&mut self, ssrc: u32) {
        self.waiting.remove(&ssrc);
    }

    pub fn forget(&mut self, ssrc: u32) {
        self.waiting.remove(&ssrc);
    }

    pub fn clear(&mut self) {
        self.waiting.clear();
    }

    /// SSRCs that have been silent too long; each is reported once.
    pub fn check(&mut self, now: Instant) -> Vec<u32> {
        let stalled: Vec<u32> =
            self.waiting.iter().filter(|(_, t)| now.duration_since(**t) >= STALL_AFTER).map(|(s, _)| *s).collect();
        for s in &stalled {
            self.waiting.remove(s);
        }
        stalled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_speaking_without_audio_once() {
        let t0 = Instant::now();
        let mut d = StallDetector::default();
        d.signal(7, true, t0);
        assert!(d.check(t0 + Duration::from_secs(5)).is_empty());
        // A repeated signal doesn't push the deadline back.
        d.signal(7, true, t0 + Duration::from_secs(5));
        assert_eq!(d.check(t0 + STALL_AFTER), vec![7]);
        assert!(d.check(t0 + STALL_AFTER * 3).is_empty(), "reported only once");
    }

    #[test]
    fn audio_or_stop_clears_the_signal() {
        let t0 = Instant::now();
        let mut d = StallDetector::default();
        d.signal(1, true, t0);
        d.signal(2, true, t0);
        d.signal(3, true, t0);
        d.audio(1);
        d.signal(2, false, t0 + Duration::from_secs(1));
        assert_eq!(d.check(t0 + STALL_AFTER), vec![3]);
        // A later sentence is checked again.
        d.signal(1, true, t0 + Duration::from_secs(10));
        assert_eq!(d.check(t0 + Duration::from_secs(10) + STALL_AFTER), vec![1]);
    }
}
