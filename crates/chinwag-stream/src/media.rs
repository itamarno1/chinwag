//! The sending thread: frames -> H.264 -> DAVE -> RTP -> UDP, plus a
//! feedback thread that answers keyframe requests and retransmits lost packets.

use crate::audio::{AudioSource, FRAME_SAMPLES};
use crate::encoder::H264Encoder;
use crate::rtp::{self, Feedback, Transport};
use crate::source::FrameSource;
use crate::{Shared, StreamEvent, lock};
use davey::{Codec, MediaType};
use std::collections::VecDeque;
use std::net::UdpSocket;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

const HISTORY: usize = 1024;
const SENDER_REPORT_EVERY: Duration = Duration::from_secs(5);

pub(crate) struct MediaParams {
    pub socket: UdpSocket,
    pub secret: Vec<u8>,
    pub audio_ssrc: u32,
    pub video_ssrc: u32,
    pub rtx_ssrc: u32,
    pub width: usize,
    pub height: usize,
    pub fps: u32,
    pub bitrate: u32,
}

/// Recently sent packets, for retransmission.
struct History {
    packets: VecDeque<(u16, u32, bool, Vec<u8>)>,
}

impl History {
    fn push(&mut self, seq: u16, ts: u32, marker: bool, payload: Vec<u8>) {
        if self.packets.len() == HISTORY {
            self.packets.pop_front();
        }
        self.packets.push_back((seq, ts, marker, payload));
    }
    fn get(&self, seq: u16) -> Option<&(u16, u32, bool, Vec<u8>)> {
        self.packets.iter().rev().find(|p| p.0 == seq)
    }
}

fn random_u32() -> u32 {
    (uuid::Uuid::new_v4().as_u128() & 0xFFFF_FFFF) as u32
}

pub(crate) fn spawn(
    p: MediaParams,
    shared: Arc<Shared>,
    source: Box<dyn FrameSource>,
    audio: Option<Box<dyn AudioSource>>,
    events: UnboundedSender<StreamEvent>,
) {
    std::thread::Builder::new()
        .name("chinwag-stream".into())
        .spawn(move || {
            if let Err(e) = run(p, shared.clone(), source, audio, &events) {
                tracing::warn!("stream sender stopped: {e}");
                let _ = events.send(StreamEvent::Failed(e));
            }
            shared.stop.store(true, Ordering::Relaxed);
        })
        .expect("spawning the stream thread");
}

fn run(
    p: MediaParams,
    shared: Arc<Shared>,
    mut source: Box<dyn FrameSource>,
    audio: Option<Box<dyn AudioSource>>,
    events: &UnboundedSender<StreamEvent>,
) -> Result<(), String> {
    let transport =
        Arc::new(Mutex::new(Transport::new(&p.secret, random_u32()).ok_or("Discord sent an unusable encryption key")?));
    let history = Arc::new(Mutex::new(History { packets: VecDeque::with_capacity(HISTORY) }));
    let socket = Arc::new(p.socket);
    spawn_feedback(socket.clone(), transport.clone(), history.clone(), shared.clone(), p.video_ssrc, p.rtx_ssrc);
    if let Some(audio) = audio {
        let (socket, transport, shared, ev) = (socket.clone(), transport.clone(), shared.clone(), events.clone());
        let ssrc = p.audio_ssrc;
        let spawned = std::thread::Builder::new().name("chinwag-stream-opus".into()).spawn(move || {
            if let Err(e) = run_audio(&socket, &transport, &shared, audio, ssrc, &ev) {
                tracing::warn!("stream audio stopped: {e}");
                let _ = ev.send(StreamEvent::AudioProblem(format!("Stream audio stopped: {e}")));
            }
        });
        if let Err(e) = spawned {
            let _ = events.send(StreamEvent::AudioProblem(format!("Stream audio unavailable: {e}")));
        }
    }

    let mut encoder = H264Encoder::new(p.width, p.height, p.fps, p.bitrate)?;
    let interval = Duration::from_secs_f64(1.0 / p.fps.max(1) as f64);
    let ts_base = random_u32();
    let start = Instant::now();
    let mut next = Instant::now();
    let mut seq = random_u32() as u16;
    let (mut packets, mut octets) = (0u32, 0u32);
    let mut last_report = Instant::now();
    let mut last_key: Option<Instant> = None;
    let mut live = false;

    while !shared.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > interval * 3 {
            next = now; // we fell behind; don't try to catch up
        }
        next += interval;
        if source.ended() {
            let _ = events.send(StreamEvent::SourceEnded);
            break;
        }
        if shared.paused.load(Ordering::Relaxed) {
            continue;
        }
        let Some(frame) = source.frame() else { continue };
        let ts = ts_base.wrapping_add((start.elapsed().as_secs_f64() * 90_000.0) as u32);

        let interval_ms = shared.keyframe_interval_ms.load(Ordering::Relaxed);
        let due = last_key.is_none_or(|t| t.elapsed() >= Duration::from_millis(interval_ms as u64));
        let want_key = shared.keyframe.swap(false, Ordering::Relaxed) || due;
        let Some((bitstream, is_key)) = encoder.encode(&frame, want_key) else { continue };

        // End-to-end encrypt (DAVE). Never send unencrypted video while E2EE
        // is negotiating; ask for a keyframe once it's ready instead.
        let payload = {
            let mut dave = lock(&shared.dave);
            if dave.version == 0 {
                bitstream
            } else {
                match dave.session.as_mut() {
                    Some(s) if s.is_ready() => match s.encrypt(MediaType::VIDEO, Codec::H264, &bitstream) {
                        Ok(c) => c.into_owned(),
                        Err(e) => {
                            tracing::warn!("DAVE encryption failed: {e:?}");
                            shared.keyframe.store(true, Ordering::Relaxed);
                            continue;
                        }
                    },
                    _ => {
                        shared.keyframe.store(true, Ordering::Relaxed);
                        continue;
                    }
                }
            }
        };
        if is_key {
            last_key = Some(Instant::now());
        }

        let nalus = rtp::split_annexb(&payload);
        let chunks = rtp::packetize_h264(&nalus, rtp::MAX_PAYLOAD);
        let last = chunks.len().saturating_sub(1);
        for (i, chunk) in chunks.into_iter().enumerate() {
            seq = seq.wrapping_add(1);
            let marker = i == last;
            let packet = rtp::video_packet(&mut lock(&transport), marker, seq, ts, p.video_ssrc, &chunk);
            if let Err(e) = socket.send(&packet) {
                tracing::debug!("video send failed: {e}");
            }
            packets = packets.wrapping_add(1);
            octets = octets.wrapping_add(chunk.len() as u32);
            lock(&history).push(seq, ts, marker, chunk);
        }
        if !live {
            live = true;
            let _ = events.send(StreamEvent::Live);
        }
        if last_report.elapsed() >= SENDER_REPORT_EVERY {
            last_report = Instant::now();
            let (header, body) = rtp::sender_report(p.video_ssrc, ts, packets, octets);
            let sr = lock(&transport).seal(&header, &body);
            let _ = socket.send(&sr);
        }
    }
    Ok(())
}

/// Opus bitrate for stream audio (stereo music and game sound).
const AUDIO_BITRATE: i32 = 128_000;
const FRAME: Duration = Duration::from_millis(20);
/// Silence frames sent when audio stops, so receivers end it cleanly.
const SILENCE_FRAMES: u32 = 5;

/// Sends stream audio: every 20 ms one frame -> Opus -> DAVE -> RTP -> UDP.
/// Nothing is sent while there's no audio (after a few silence frames).
fn run_audio(
    socket: &UdpSocket,
    transport: &Mutex<Transport>,
    shared: &Shared,
    mut source: Box<dyn AudioSource>,
    ssrc: u32,
    events: &UnboundedSender<StreamEvent>,
) -> Result<(), String> {
    let mut encoder = opus2::Encoder::new(crate::audio::RATE, opus2::Channels::Stereo, opus2::Application::Audio)
        .map_err(|e| format!("Opus encoder: {e}"))?;
    encoder.set_bitrate(opus2::Bitrate::Bits(AUDIO_BITRATE)).map_err(|e| format!("Opus bitrate: {e}"))?;
    let mut pcm = vec![0f32; FRAME_SAMPLES];
    let mut opus = vec![0u8; 4000];
    let mut seq = random_u32() as u16;
    let mut ts = random_u32();
    let mut next = Instant::now();
    let mut silence_left = 0u32;
    let (mut packets, mut octets) = (0u32, 0u32);
    let mut last_report = Instant::now();
    let mut reported_problem = false;

    while !shared.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        } else if now - next > FRAME * 5 {
            next = now;
        }
        next += FRAME;
        ts = ts.wrapping_add(960);

        if !reported_problem && let Some(p) = source.problem() {
            reported_problem = true;
            let _ = events.send(StreamEvent::AudioProblem(p));
        }
        let have = source.read(&mut pcm) && !shared.paused.load(Ordering::Relaxed);
        let frame: Vec<u8> = if have {
            silence_left = SILENCE_FRAMES;
            let n = encoder.encode_float(&pcm, &mut opus).map_err(|e| format!("Opus: {e}"))?;
            opus[..n].to_vec()
        } else if silence_left > 0 {
            silence_left -= 1;
            rtp::OPUS_SILENCE.to_vec()
        } else {
            continue;
        };
        // DAVE, as for video: nothing goes out unencrypted while E2EE is on.
        let payload = {
            let mut dave = lock(&shared.dave);
            if dave.version == 0 {
                frame
            } else {
                match dave.session.as_mut() {
                    Some(s) if s.is_ready() => match s.encrypt(MediaType::AUDIO, Codec::OPUS, &frame) {
                        Ok(c) => c.into_owned(),
                        Err(e) => {
                            tracing::debug!("DAVE audio encryption failed: {e:?}");
                            continue;
                        }
                    },
                    _ => continue,
                }
            }
        };
        seq = seq.wrapping_add(1);
        let packet = rtp::audio_packet(&mut lock(transport), seq, ts, ssrc, &payload);
        if let Err(e) = socket.send(&packet) {
            tracing::debug!("audio send failed: {e}");
        }
        packets = packets.wrapping_add(1);
        octets = octets.wrapping_add(payload.len() as u32);
        if last_report.elapsed() >= SENDER_REPORT_EVERY {
            last_report = Instant::now();
            let (header, body) = rtp::sender_report(ssrc, ts, packets, octets);
            let sr = lock(transport).seal(&header, &body);
            let _ = socket.send(&sr);
        }
    }
    Ok(())
}

/// Reads RTCP from Discord: keyframe requests and NACKs (answered via RTX).
fn spawn_feedback(
    socket: Arc<UdpSocket>,
    transport: Arc<Mutex<Transport>>,
    history: Arc<Mutex<History>>,
    shared: Arc<Shared>,
    video_ssrc: u32,
    rtx_ssrc: u32,
) {
    let _ = std::thread::Builder::new().name("chinwag-stream-rtcp".into()).spawn(move || {
        let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
        let mut buf = [0u8; 2048];
        let mut rtx_seq = random_u32() as u16;
        while !shared.stop.load(Ordering::Relaxed) {
            let n = match socket.recv(&mut buf) {
                Ok(n) => n,
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
                Err(e) => {
                    tracing::debug!("stream socket closed: {e}");
                    break;
                }
            };
            let pkt = &buf[..n];
            if !rtp::is_rtcp(pkt) {
                continue;
            }
            let Some(plain) = lock(&transport).open(pkt, 8) else { continue };
            for fb in rtp::parse_rtcp(&plain, video_ssrc) {
                match fb {
                    Feedback::Keyframe => {
                        tracing::debug!("keyframe requested");
                        shared.keyframe.store(true, Ordering::Relaxed);
                    }
                    Feedback::Nack(lost) => {
                        for s in lost {
                            let entry = lock(&history).get(s).cloned();
                            if let Some((orig, ts, marker, payload)) = entry {
                                rtx_seq = rtx_seq.wrapping_add(1);
                                let pkt = rtp::rtx_packet(
                                    &mut lock(&transport),
                                    marker,
                                    rtx_seq,
                                    ts,
                                    rtx_ssrc,
                                    orig,
                                    &payload,
                                );
                                let _ = socket.send(&pkt);
                            }
                        }
                    }
                }
            }
        }
    });
}
