//! RTP/RTCP building blocks for sending video to Discord over UDP.

use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use std::time::{SystemTime, UNIX_EPOCH};

/// Dynamic payload types we announce in Select Protocol.
pub const OPUS_PT: u8 = 120;
pub const VIDEO_PT: u8 = 101;
pub const RTX_PT: u8 = 102;

/// Largest RTP payload we put in one packet (stays well under common MTUs
/// once headers, extensions, the tag and the nonce are added).
pub const MAX_PAYLOAD: usize = 1100;

/// One-byte RTP header extensions sent on every video packet: playout-delay
/// (ID 6, min 0, max 10 × 10 ms) as listed in Userdoccers' native extension table.
pub const VIDEO_EXTENSIONS: [u8; 4] = [0x62, 0x00, 0x00, 0x0A];
const EXTENSION_WORDS: u16 = (VIDEO_EXTENSIONS.len() / 4) as u16;

/// Speaking flag for stream audio ("context audio for video").
pub const SOUNDSHARE: u8 = 1 << 1;

/// One-byte RTP header extensions on stream audio packets: Discord's
/// speaking extension (ID 9) saying SOUNDSHARE (bit 0x04 in its encoding),
/// padded to a word.
pub const AUDIO_EXTENSIONS: [u8; 4] = [0x90, speaking_extension(SOUNDSHARE), 0x00, 0x00];

/// Converts gateway speaking flags to the speaking extension byte:
/// VOICE and SOUNDSHARE move up one bit, PRIORITY moves to bit 0.
pub const fn speaking_extension(flags: u8) -> u8 {
    ((flags & 0x03) << 1) | ((flags & 0x04) >> 2)
}

/// Opus "silence" frame, sent a few times when audio stops.
pub const OPUS_SILENCE: [u8; 3] = [0xF8, 0xFF, 0xFE];

const TAG_LEN: usize = 16;
const NONCE_LEN: usize = 4;

/// AES-256-GCM transport encryption in Discord's "rtpsize" mode: the clear
/// header is authenticated, the rest encrypted, and a 4-byte big-endian
/// counter (the nonce) is appended.
pub struct Transport {
    key: LessSafeKey,
    counter: u32,
}

impl Transport {
    pub fn new(secret: &[u8], first_nonce: u32) -> Option<Self> {
        let key = UnboundKey::new(&AES_256_GCM, secret).ok()?;
        Some(Self { key: LessSafeKey::new(key), counter: first_nonce })
    }

    fn nonce(counter: u32) -> Nonce {
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&counter.to_be_bytes());
        Nonce::assume_unique_for_key(n)
    }

    /// Encrypts `plaintext` after the clear `header`, returning the packet.
    pub fn seal(&mut self, header: &[u8], plaintext: &[u8]) -> Vec<u8> {
        let counter = self.counter;
        self.counter = self.counter.wrapping_add(1);
        let mut body = plaintext.to_vec();
        let tag = self
            .key
            .seal_in_place_separate_tag(Self::nonce(counter), Aad::from(header), &mut body)
            .expect("AES-GCM encryption cannot fail for valid sizes");
        let mut out = Vec::with_capacity(header.len() + body.len() + TAG_LEN + NONCE_LEN);
        out.extend_from_slice(header);
        out.extend_from_slice(&body);
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&counter.to_be_bytes());
        out
    }

    /// Decrypts a packet whose first `clear_len` bytes are the clear header.
    /// Returns the header followed by the plaintext.
    pub fn open(&self, packet: &[u8], clear_len: usize) -> Option<Vec<u8>> {
        if packet.len() < clear_len + TAG_LEN + NONCE_LEN {
            return None;
        }
        let (rest, nonce) = packet.split_at(packet.len() - NONCE_LEN);
        let (header, ciphertext) = rest.split_at(clear_len);
        let counter = u32::from_be_bytes(nonce.try_into().ok()?);
        let mut buf = ciphertext.to_vec();
        let plain = self.key.open_in_place(Self::nonce(counter), Aad::from(header), &mut buf).ok()?;
        let mut out = header.to_vec();
        out.extend_from_slice(plain);
        Some(out)
    }
}

/// Fixed RTP header plus the one-byte-extension preamble.
pub fn rtp_header(pt: u8, marker: bool, seq: u16, ts: u32, ssrc: u32) -> Vec<u8> {
    let mut h = Vec::with_capacity(16);
    h.push(0x80 | 0x10); // version 2, extension bit
    h.push(pt | if marker { 0x80 } else { 0 });
    h.extend_from_slice(&seq.to_be_bytes());
    h.extend_from_slice(&ts.to_be_bytes());
    h.extend_from_slice(&ssrc.to_be_bytes());
    h.extend_from_slice(&[0xBE, 0xDE]);
    h.extend_from_slice(&EXTENSION_WORDS.to_be_bytes());
    h
}

/// Builds an encrypted video RTP packet. The extension elements travel in the
/// encrypted part, as required by the rtpsize modes.
pub fn video_packet(t: &mut Transport, marker: bool, seq: u16, ts: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let header = rtp_header(VIDEO_PT, marker, seq, ts, ssrc);
    let mut plain = Vec::with_capacity(VIDEO_EXTENSIONS.len() + payload.len());
    plain.extend_from_slice(&VIDEO_EXTENSIONS);
    plain.extend_from_slice(payload);
    t.seal(&header, &plain)
}

/// Builds an encrypted Opus RTP packet for the stream's audio SSRC.
pub fn audio_packet(t: &mut Transport, seq: u16, ts: u32, ssrc: u32, opus: &[u8]) -> Vec<u8> {
    let header = rtp_header(OPUS_PT, false, seq, ts, ssrc);
    let mut plain = Vec::with_capacity(AUDIO_EXTENSIONS.len() + opus.len());
    plain.extend_from_slice(&AUDIO_EXTENSIONS);
    plain.extend_from_slice(opus);
    t.seal(&header, &plain)
}

/// Builds an RTX (retransmission) packet for an earlier video packet.
pub fn rtx_packet(
    t: &mut Transport,
    marker: bool,
    seq: u16,
    ts: u32,
    rtx_ssrc: u32,
    orig_seq: u16,
    payload: &[u8],
) -> Vec<u8> {
    let header = rtp_header(RTX_PT, marker, seq, ts, rtx_ssrc);
    let mut plain = Vec::with_capacity(VIDEO_EXTENSIONS.len() + 2 + payload.len());
    plain.extend_from_slice(&VIDEO_EXTENSIONS);
    plain.extend_from_slice(&orig_seq.to_be_bytes());
    plain.extend_from_slice(payload);
    t.seal(&header, &plain)
}

/// Splits an Annex-B H.264 stream into NAL units (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    // (start of start code, first byte of the NAL unit)
    let mut codes: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            codes.push((start, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::with_capacity(codes.len());
    for (k, &(_, nal_start)) in codes.iter().enumerate() {
        let end = codes.get(k + 1).map_or(data.len(), |c| c.0);
        if end > nal_start {
            out.push(&data[nal_start..end]);
        }
    }
    out
}

/// RFC 6184 packetization: small NAL units go as-is, large ones as FU-A.
pub fn packetize_h264(nalus: &[&[u8]], max: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for nal in nalus {
        if nal.is_empty() {
            continue;
        }
        if nal.len() <= max {
            out.push(nal.to_vec());
            continue;
        }
        let indicator = (nal[0] & 0xE0) | 28;
        let nal_type = nal[0] & 0x1F;
        let chunks: Vec<&[u8]> = nal[1..].chunks(max - 2).collect();
        let last = chunks.len() - 1;
        for (i, chunk) in chunks.iter().enumerate() {
            let mut fu = Vec::with_capacity(chunk.len() + 2);
            fu.push(indicator);
            let mut header = nal_type;
            if i == 0 {
                header |= 0x80;
            }
            if i == last {
                header |= 0x40;
            }
            fu.push(header);
            fu.extend_from_slice(chunk);
            out.push(fu);
        }
    }
    out
}

/// An RTCP Sender Report: (clear 8-byte header, 20-byte body to encrypt).
pub fn sender_report(ssrc: u32, rtp_ts: u32, packets: u32, octets: u32) -> ([u8; 8], [u8; 20]) {
    let mut header = [0u8; 8];
    header[0] = 0x80;
    header[1] = 200;
    header[2..4].copy_from_slice(&6u16.to_be_bytes());
    header[4..8].copy_from_slice(&ssrc.to_be_bytes());
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let ntp_secs = now.as_secs() + 2_208_988_800;
    let ntp_frac = ((now.subsec_nanos() as u64) << 32) / 1_000_000_000;
    let mut body = [0u8; 20];
    body[0..4].copy_from_slice(&(ntp_secs as u32).to_be_bytes());
    body[4..8].copy_from_slice(&(ntp_frac as u32).to_be_bytes());
    body[8..12].copy_from_slice(&rtp_ts.to_be_bytes());
    body[12..16].copy_from_slice(&packets.to_be_bytes());
    body[16..20].copy_from_slice(&octets.to_be_bytes());
    (header, body)
}

/// The parts of a received RTP header we need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub marker: bool,
    pub payload_type: u8,
    pub seq: u16,
    pub ts: u32,
    pub ssrc: u32,
    /// Bytes sent in the clear (fixed header, CSRCs and the extension
    /// preamble); the rest is encrypted in the rtpsize modes.
    pub clear_len: usize,
    /// Length of the extension elements (they open the decrypted part).
    pub extension_len: usize,
    pub padding: bool,
}

/// Parses an RTP header (before decryption).
pub fn parse_rtp(packet: &[u8]) -> Option<RtpHeader> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrcs = (packet[0] & 0x0F) as usize;
    let mut clear_len = 12 + 4 * csrcs;
    let mut extension_len = 0;
    if packet[0] & 0x10 != 0 {
        let words = u16::from_be_bytes([*packet.get(clear_len + 2)?, *packet.get(clear_len + 3)?]) as usize;
        clear_len += 4;
        extension_len = words * 4;
    }
    if packet.len() < clear_len {
        return None;
    }
    Some(RtpHeader {
        marker: packet[1] & 0x80 != 0,
        payload_type: packet[1] & 0x7F,
        seq: u16::from_be_bytes([packet[2], packet[3]]),
        ts: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
        ssrc: u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
        clear_len,
        extension_len,
        padding: packet[0] & 0x20 != 0,
    })
}

/// The media payload of a decrypted RTP packet (`plain` = clear header
/// followed by the decrypted part): skips extensions, removes padding.
pub fn rtp_payload<'a>(h: &RtpHeader, plain: &'a [u8]) -> Option<&'a [u8]> {
    let mut end = plain.len();
    if h.padding {
        end = end.checked_sub(*plain.last()? as usize)?;
    }
    plain.get(h.clear_len + h.extension_len..end)
}

/// RTCP Picture Loss Indication (asks the sender for a keyframe):
/// (clear 8-byte header, body to encrypt).
pub fn rtcp_pli(sender_ssrc: u32, media_ssrc: u32) -> ([u8; 8], Vec<u8>) {
    let mut header = [0x81, 206, 0, 2, 0, 0, 0, 0];
    header[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    (header, media_ssrc.to_be_bytes().to_vec())
}

/// RTCP Generic NACK for lost sequence numbers.
pub fn rtcp_nack(sender_ssrc: u32, media_ssrc: u32, lost: &[u16]) -> ([u8; 8], Vec<u8>) {
    let mut sorted = lost.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut fcis: Vec<(u16, u16)> = Vec::new();
    for s in sorted {
        match fcis.last_mut() {
            Some((pid, blp)) if s.wrapping_sub(*pid) >= 1 && s.wrapping_sub(*pid) <= 16 => {
                *blp |= 1 << (s.wrapping_sub(*pid) - 1);
            }
            _ => fcis.push((s, 0)),
        }
    }
    let mut body = media_ssrc.to_be_bytes().to_vec();
    for (pid, blp) in &fcis {
        body.extend_from_slice(&pid.to_be_bytes());
        body.extend_from_slice(&blp.to_be_bytes());
    }
    let words = (8 + body.len()) / 4 - 1;
    let mut header = [0x81, 205, 0, 0, 0, 0, 0, 0];
    header[2..4].copy_from_slice(&(words as u16).to_be_bytes());
    header[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    (header, body)
}

/// An empty RTCP Receiver Report, sent now and then to keep the UDP path open.
pub fn rtcp_receiver_report(sender_ssrc: u32) -> [u8; 8] {
    let mut header = [0x80, 201, 0, 1, 0, 0, 0, 0];
    header[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    header
}

/// What a viewer (through Discord's server) asked us for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feedback {
    /// PLI or FIR: send a keyframe.
    Keyframe,
    /// Generic NACK: these sequence numbers were lost.
    Nack(Vec<u16>),
}

/// True if a UDP packet is RTCP (payload types 192..=223 share the byte).
pub fn is_rtcp(packet: &[u8]) -> bool {
    packet.len() >= 8 && (192..=223).contains(&packet[1])
}

/// Parses a (decrypted) compound RTCP packet for feedback about `ssrc`.
pub fn parse_rtcp(data: &[u8], ssrc: u32) -> Vec<Feedback> {
    let mut out = Vec::new();
    let mut off = 0;
    while off + 4 <= data.len() {
        let b0 = data[off];
        let pt = data[off + 1];
        let len = (u16::from_be_bytes([data[off + 2], data[off + 3]]) as usize + 1) * 4;
        if b0 >> 6 != 2 || off + len > data.len() {
            break;
        }
        let pkt = &data[off..off + len];
        let fmt = b0 & 0x1F;
        let media_ssrc = pkt.get(8..12).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        match (pt, fmt) {
            (206, 1) if media_ssrc == Some(ssrc) => out.push(Feedback::Keyframe),
            // FIR names the target SSRC inside its FCI entries.
            (206, 4) => {
                if pkt.get(12..).unwrap_or(&[]).as_chunks::<8>().0.iter().any(|f| f[..4] == ssrc.to_be_bytes()) {
                    out.push(Feedback::Keyframe);
                }
            }
            (205, 1) if media_ssrc == Some(ssrc) => {
                let mut lost = Vec::new();
                for fci in pkt[12..].as_chunks::<4>().0 {
                    let pid = u16::from_be_bytes([fci[0], fci[1]]);
                    let blp = u16::from_be_bytes([fci[2], fci[3]]);
                    lost.push(pid);
                    for b in 0..16u16 {
                        if blp & (1 << b) != 0 {
                            lost.push(pid.wrapping_add(b + 1));
                        }
                    }
                }
                out.push(Feedback::Nack(lost));
            }
            _ => {}
        }
        off += len;
    }
    out
}

/// Builds the 74-byte IP discovery request.
pub fn ip_discovery_request(ssrc: u32) -> [u8; 74] {
    let mut p = [0u8; 74];
    p[0..2].copy_from_slice(&1u16.to_be_bytes());
    p[2..4].copy_from_slice(&70u16.to_be_bytes());
    p[4..8].copy_from_slice(&ssrc.to_be_bytes());
    p
}

/// Parses the IP discovery response into (address, port).
pub fn ip_discovery_response(p: &[u8]) -> Option<(String, u16)> {
    if p.len() < 74 || u16::from_be_bytes([p[0], p[1]]) != 2 {
        return None;
    }
    let addr = &p[8..72];
    let end = addr.iter().position(|b| *b == 0).unwrap_or(addr.len());
    let ip = std::str::from_utf8(&addr[..end]).ok()?.to_string();
    let port = u16::from_be_bytes([p[72], p[73]]);
    Some((ip, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_roundtrip_and_layout() {
        let key = [7u8; 32];
        let mut tx = Transport::new(&key, 41).unwrap();
        let rx = Transport::new(&key, 0).unwrap();
        let pkt = video_packet(&mut tx, true, 9, 1234, 0xAABBCCDD, b"hello");
        // 12 fixed + 4 extension preamble in the clear
        assert_eq!(&pkt[..2], &[0x90, 0x80 | VIDEO_PT]);
        assert_eq!(&pkt[12..16], &[0xBE, 0xDE, 0x00, 0x01]);
        assert_eq!(&pkt[pkt.len() - 4..], &41u32.to_be_bytes());
        let plain = rx.open(&pkt, 16).unwrap();
        assert_eq!(&plain[16..20], &VIDEO_EXTENSIONS);
        assert_eq!(&plain[20..], b"hello");
        // Tampering with the clear header breaks authentication.
        let mut bad = pkt.clone();
        bad[3] ^= 1;
        assert!(rx.open(&bad, 16).is_none());
    }

    #[test]
    fn audio_packet_layout() {
        assert_eq!(speaking_extension(1), 0x02);
        assert_eq!(speaking_extension(SOUNDSHARE), 0x04);
        assert_eq!(speaking_extension(1 | 4), 0x03);
        let key = [3u8; 32];
        let mut tx = Transport::new(&key, 0).unwrap();
        let rx = Transport::new(&key, 0).unwrap();
        let pkt = audio_packet(&mut tx, 5, 960, 77, &OPUS_SILENCE);
        assert_eq!(&pkt[..2], &[0x90, OPUS_PT]);
        let plain = rx.open(&pkt, 16).unwrap();
        assert_eq!(&plain[16..20], &[0x90, 0x04, 0, 0]);
        assert_eq!(&plain[20..], &OPUS_SILENCE);
    }

    #[test]
    fn splits_annexb_with_mixed_start_codes() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 0, 1, 0x65, 9, 9];
        let n = split_annexb(&data);
        assert_eq!(n, vec![&[0x67u8, 1, 2][..], &[0x68, 3, 0][..], &[0x65, 9, 9][..]]);
    }

    #[test]
    fn fu_a_fragmentation() {
        let mut nal = vec![0x65u8];
        nal.extend((0..250u32).map(|i| i as u8));
        let small = [0x67u8, 1, 2];
        let pkts = packetize_h264(&[&small, &nal], 100);
        assert_eq!(pkts[0], small);
        let fus = &pkts[1..];
        assert_eq!(fus.len(), 3); // 250 bytes / 98 per fragment
        assert_eq!(fus[0][0], 0x60 | 28);
        assert_eq!(fus[0][1], 0x80 | 5);
        assert_eq!(fus[1][1], 5);
        assert_eq!(fus[2][1], 0x40 | 5);
        let rebuilt: Vec<u8> = fus.iter().flat_map(|f| f[2..].to_vec()).collect();
        assert_eq!(rebuilt, nal[1..]);
    }

    #[test]
    fn parses_pli_fir_and_nack() {
        let ssrc = 0x01020304u32;
        let mut pli = vec![0x81, 206, 0, 2, 0, 0, 0, 9];
        pli.extend(ssrc.to_be_bytes());
        let mut nack = vec![0x81, 205, 0, 3, 0, 0, 0, 9];
        nack.extend(ssrc.to_be_bytes());
        nack.extend([0x00, 0x10, 0b0000_0000, 0b0000_0101]); // 16, 17, 19
        let mut fir = vec![0x84, 206, 0, 4, 0, 0, 0, 9, 0, 0, 0, 0];
        fir.extend(ssrc.to_be_bytes());
        fir.extend([1, 0, 0, 0]);
        let mut compound = pli.clone();
        compound.extend(&nack);
        compound.extend(&fir);
        let fb = parse_rtcp(&compound, ssrc);
        assert_eq!(fb, vec![Feedback::Keyframe, Feedback::Nack(vec![16, 17, 19]), Feedback::Keyframe]);
        assert!(parse_rtcp(&pli, 999).is_empty(), "feedback for other SSRCs is ignored");
        assert!(is_rtcp(&compound) && !is_rtcp(&[0x90, 101, 0, 0, 0, 0, 0, 0]));
    }

    #[test]
    fn receive_side_roundtrip() {
        let key = [9u8; 32];
        let mut tx = Transport::new(&key, 1).unwrap();
        let rx = Transport::new(&key, 0).unwrap();
        let pkt = video_packet(&mut tx, true, 700, 90_000, 42, b"frame");
        let h = parse_rtp(&pkt).unwrap();
        assert_eq!((h.marker, h.payload_type, h.seq, h.ts, h.ssrc), (true, VIDEO_PT, 700, 90_000, 42));
        assert_eq!((h.clear_len, h.extension_len), (16, 4));
        let plain = rx.open(&pkt, h.clear_len).unwrap();
        assert_eq!(rtp_payload(&h, &plain), Some(&b"frame"[..]));

        // Our own NACK and PLI parse back as feedback.
        let (hd, body) = rtcp_nack(1, 42, &[10, 11, 13, 40]);
        let mut nack = hd.to_vec();
        nack.extend(body);
        assert_eq!(parse_rtcp(&nack, 42), vec![Feedback::Nack(vec![10, 11, 13, 40])]);
        let (hd, body) = rtcp_pli(1, 42);
        let mut pli = hd.to_vec();
        pli.extend(body);
        assert_eq!(parse_rtcp(&pli, 42), vec![Feedback::Keyframe]);
    }

    #[test]
    fn ip_discovery_roundtrip() {
        let req = ip_discovery_request(77);
        assert_eq!(&req[..8], &[0, 1, 0, 70, 0, 0, 0, 77]);
        let mut resp = [0u8; 74];
        resp[0..2].copy_from_slice(&2u16.to_be_bytes());
        resp[8..19].copy_from_slice(b"203.0.113.5");
        resp[72..74].copy_from_slice(&50000u16.to_be_bytes());
        assert_eq!(ip_discovery_response(&resp), Some(("203.0.113.5".into(), 50000)));
    }
}
