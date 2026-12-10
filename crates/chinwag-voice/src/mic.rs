//! The microphone as a never-ending songbird input.

use crate::audio::{Shared, lock};
use songbird::input::core::io::MediaSource;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;

/// Silence handed out when the mic buffer is empty (10 ms of stereo).
const SILENCE_SAMPLES: usize = 480 * 2;

/// Reads 48 kHz interleaved stereo f32 (little endian) from the mic buffer.
/// Never blocks and never ends: gaps are filled with short silence, so
/// songbird's mixer always has something to read.
pub(crate) struct MicSource {
    shared: Arc<Shared>,
}

impl MicSource {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self { shared }
    }
}

impl Read for MicSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Whole stereo frames only (8 bytes each).
        let max_samples = (buf.len() / 8) * 2;
        if max_samples == 0 {
            buf.fill(0);
            return Ok(buf.len());
        }
        let mut mic = lock(&self.shared.mic);
        let available = (mic.len() / 2) * 2;
        if available == 0 {
            let n = max_samples.min(SILENCE_SAMPLES);
            buf[..n * 4].fill(0);
            return Ok(n * 4);
        }
        let n = available.min(max_samples);
        for (i, s) in mic.drain(..n).enumerate() {
            buf[i * 4..i * 4 + 4].copy_from_slice(&s.to_le_bytes());
        }
        Ok(n * 4)
    }
}

impl Seek for MicSource {
    fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "live microphone input can't seek"))
    }
}

impl MediaSource for MicSource {
    fn is_seekable(&self) -> bool {
        false
    }
    fn byte_len(&self) -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_frames_and_fills_gaps_with_silence() {
        let shared = Arc::new(Shared::new(-50.0, false, false));
        let mut src = MicSource::new(shared.clone());
        let mut buf = [1u8; 4096];
        // Empty buffer: short silence, never EOF.
        assert_eq!(src.read(&mut buf).unwrap(), SILENCE_SAMPLES * 4);
        assert!(buf[..SILENCE_SAMPLES * 4].iter().all(|b| *b == 0));
        // Odd sample counts are trimmed to whole frames.
        lock(&shared.mic).extend([0.25f32, -0.25, 0.5]);
        assert_eq!(src.read(&mut buf).unwrap(), 8);
        assert_eq!(f32::from_le_bytes(buf[0..4].try_into().unwrap()), 0.25);
        assert_eq!(f32::from_le_bytes(buf[4..8].try_into().unwrap()), -0.25);
        assert_eq!(lock(&shared.mic).len(), 1);
    }
}
