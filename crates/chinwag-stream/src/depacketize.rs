//! Receiving video: putting RTP packets back in order, asking for lost ones,
//! and turning H.264 RTP payloads back into Annex-B frames.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

/// How long a missing packet is waited for (with NACKs) before the frame
/// is given up and a keyframe is requested instead.
const GIVE_UP_AFTER: Duration = Duration::from_millis(300);
const NACK_EVERY: Duration = Duration::from_millis(40);
const MAX_NACKS: u32 = 4;
const MAX_PACKETS: usize = 4096;

struct Packet {
    ts: u32,
    marker: bool,
    payload: Vec<u8>,
}

/// What `Assembler::pop` found.
#[derive(Debug, PartialEq, Eq)]
pub enum Pop {
    /// A complete frame: the payloads of its packets, in order.
    Frame {
        ts: u32,
        payloads: Vec<Vec<u8>>,
    },
    /// Packets were lost for good; the decoder needs a keyframe.
    Lost,
    Nothing,
}

/// Reorders packets of one video stream and hands out whole frames.
#[derive(Default)]
pub struct Assembler {
    packets: BTreeMap<u64, Packet>,
    /// Extended sequence number of the first packet of the next frame.
    next: Option<u64>,
    last: Option<u64>,
    /// Missing packets: when first noticed, last NACK, NACK count.
    missing: HashMap<u64, (Instant, Option<Instant>, u32)>,
}

impl Assembler {
    fn extend(&mut self, seq: u16) -> u64 {
        let ext = match self.last {
            // Start high so sequence numbers can go "backwards" safely.
            None => (1u64 << 32) + seq as u64,
            Some(last) => {
                let delta = seq.wrapping_sub(last as u16) as i16;
                (last as i64 + delta as i64) as u64
            }
        };
        if self.last.is_none_or(|l| ext > l) {
            self.last = Some(ext);
        }
        ext
    }

    pub fn push(&mut self, seq: u16, ts: u32, marker: bool, payload: Vec<u8>) {
        let ext = self.extend(seq);
        if self.next.is_some_and(|n| ext < n) {
            return; // late duplicate of something already handed out
        }
        self.missing.remove(&ext);
        self.packets.insert(ext, Packet { ts, marker, payload });
        if self.packets.len() > MAX_PACKETS {
            self.packets.clear();
            self.missing.clear();
            self.next = None;
        }
    }

    /// Takes the next complete frame, if there is one.
    pub fn pop(&mut self, now: Instant) -> Pop {
        // Before the first frame boundary we can't tell where frames start.
        let Some(next) = self.next.or_else(|| {
            let m = self.packets.iter().find(|(_, p)| p.marker).map(|(s, _)| *s)?;
            Some(m + 1)
        }) else {
            return Pop::Nothing;
        };
        if self.next.is_none() {
            self.packets = self.packets.split_off(&next);
            self.next = Some(next);
            // The first frame we decode should be a keyframe.
            return Pop::Lost;
        }
        let Some(last) = self.last else { return Pop::Nothing };

        // Walk from `next` to the frame's last packet.
        let mut s = next;
        let mut gap = None;
        while s <= last {
            match self.packets.get(&s) {
                Some(p) if p.marker => {
                    if gap.is_none() {
                        let ts = self.packets[&next].ts;
                        let rest = self.packets.split_off(&(s + 1));
                        let frame = std::mem::replace(&mut self.packets, rest);
                        self.next = Some(s + 1);
                        self.missing.retain(|k, _| *k > s);
                        return Pop::Frame { ts, payloads: frame.into_values().map(|p| p.payload).collect() };
                    }
                    break;
                }
                Some(_) => {}
                None => {
                    gap.get_or_insert(s);
                    self.missing.entry(s).or_insert((now, None, 0));
                }
            }
            s += 1;
        }
        let Some(first_gap) = gap else { return Pop::Nothing };
        let waited = self.missing.get(&first_gap).map_or(Duration::ZERO, |m| now.duration_since(m.0));
        if waited < GIVE_UP_AFTER {
            return Pop::Nothing;
        }
        // Give up: skip to the frame after the next frame boundary.
        if let Some(m) = self.packets.range(first_gap..).find(|(_, p)| p.marker).map(|(s, _)| *s) {
            self.packets = self.packets.split_off(&(m + 1));
            self.next = Some(m + 1);
            self.missing.retain(|k, _| *k > m);
            return Pop::Lost;
        }
        Pop::Nothing
    }

    /// Lost sequence numbers that are due for a (repeated) NACK.
    pub fn nacks(&mut self, now: Instant) -> Vec<u16> {
        let mut out = Vec::new();
        for (seq, (_, last, tries)) in self.missing.iter_mut() {
            if *tries < MAX_NACKS && last.is_none_or(|t| now.duration_since(t) >= NACK_EVERY) {
                *last = Some(now);
                *tries += 1;
                out.push(*seq as u16);
            }
        }
        out
    }
}

const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Rebuilds an Annex-B H.264 frame from RTP payloads (RFC 6184: single
/// NAL units, STAP-A and FU-A), with 4-byte start codes as WebRTC does.
pub fn h264_frame(payloads: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in payloads {
        let Some(&first) = p.first() else { continue };
        match first & 0x1F {
            1..=23 => {
                out.extend_from_slice(&START_CODE);
                out.extend_from_slice(p);
            }
            24 => {
                let mut rest = &p[1..];
                while rest.len() >= 2 {
                    let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                    let Some(nal) = rest.get(2..2 + n) else { break };
                    out.extend_from_slice(&START_CODE);
                    out.extend_from_slice(nal);
                    rest = &rest[2 + n..];
                }
            }
            28 if p.len() >= 2 => {
                if p[1] & 0x80 != 0 {
                    out.extend_from_slice(&START_CODE);
                    out.push((first & 0xE0) | (p[1] & 0x1F));
                }
                out.extend_from_slice(&p[2..]);
            }
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtp::{packetize_h264, split_annexb};

    #[test]
    fn h264_roundtrip_through_our_packetizer() {
        let mut big = vec![0x65u8];
        big.extend((0..5000u32).map(|i| (i % 251) as u8 + 1));
        let mut frame = vec![0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 0, 1, 0x68, 4, 5, 0, 0, 0, 1];
        frame.extend(&big);
        let chunks = packetize_h264(&split_annexb(&frame), 1100);
        assert!(chunks.len() > 3);
        assert_eq!(h264_frame(&chunks), frame);
        // STAP-A
        let stap = vec![24u8, 0, 2, 0x67, 9, 0, 1, 0x68];
        assert_eq!(h264_frame(&[stap]), vec![0, 0, 0, 1, 0x67, 9, 0, 0, 0, 1, 0x68]);
    }

    fn feed(a: &mut Assembler, seqs: &[(u16, bool)]) {
        for (s, m) in seqs {
            a.push(*s, *s as u32 / 3, *m, vec![*s as u8]);
        }
    }

    #[test]
    fn frames_come_out_in_order_and_gaps_are_nacked() {
        let t0 = Instant::now();
        let mut a = Assembler::default();
        // The tail of a frame we joined in the middle of, then frame 10..=12.
        feed(&mut a, &[(9, true), (11, false), (10, false)]);
        assert_eq!(a.pop(t0), Pop::Lost, "first boundary: ask for a keyframe");
        assert_eq!(a.pop(t0), Pop::Nothing, "frame not finished");
        feed(&mut a, &[(12, true)]);
        assert_eq!(a.pop(t0), Pop::Frame { ts: 3, payloads: vec![vec![10], vec![11], vec![12]] });
        // 13 lost; 14 and 15 (end) arrive.
        feed(&mut a, &[(14, false), (15, true)]);
        assert_eq!(a.pop(t0), Pop::Nothing);
        assert_eq!(a.nacks(t0), vec![13]);
        assert!(a.nacks(t0).is_empty(), "not again right away");
        assert_eq!(a.nacks(t0 + NACK_EVERY), vec![13]);
        // The retransmission arrives: the frame completes.
        feed(&mut a, &[(13, false)]);
        assert_eq!(a.pop(t0), Pop::Frame { ts: 4, payloads: vec![vec![13], vec![14], vec![15]] });
        // 16 lost for good: skip to the next frame and ask for a keyframe.
        feed(&mut a, &[(17, true), (18, false), (19, true)]);
        assert_eq!(a.pop(t0), Pop::Nothing);
        assert_eq!(a.pop(t0 + GIVE_UP_AFTER), Pop::Lost);
        assert_eq!(a.pop(t0 + GIVE_UP_AFTER), Pop::Frame { ts: 6, payloads: vec![vec![18], vec![19]] });
    }

    #[test]
    fn sequence_numbers_wrap() {
        let mut a = Assembler::default();
        feed(&mut a, &[(65534, true), (65535, false), (0, true)]);
        assert_eq!(a.pop(Instant::now()), Pop::Lost);
        assert_eq!(a.pop(Instant::now()), Pop::Frame { ts: 65535 / 3, payloads: vec![vec![255], vec![0]] });
    }
}
