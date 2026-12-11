//! Watching someone else's Go Live stream: the stream's voice-gateway
//! connection as a viewer, then a receive thread that reorders packets,
//! asks for lost ones and keyframes, rebuilds H.264 frames, removes DAVE
//! encryption and decodes them with OpenH264.

use crate::depacketize::{Assembler, Pop, h264_frame};
use crate::gateway::{MODE, Out, Ready, discover, execute_transition, handle_binary, reinit_dave};
use crate::rtp::{self, Transport};
use crate::{Command, Dave, Shared, StreamInfo, lock};
use davey::MediaType;
use futures_util::{SinkExt, StreamExt};
use openh264::formats::YUVSource;
use serde_json::{Value, json};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

/// A decoded picture, RGBA.
pub struct VideoFrame {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// The newest decoded picture, shared with whoever shows it.
#[derive(Default)]
pub struct FrameSlot {
    latest: Mutex<Option<Arc<VideoFrame>>>,
    counter: AtomicU64,
    notify: Mutex<Vec<Box<dyn Fn() + Send>>>,
}

impl FrameSlot {
    pub fn latest(&self) -> Option<Arc<VideoFrame>> {
        lock(&self.latest).clone()
    }

    /// Goes up by one with every new picture.
    pub fn counter(&self) -> u64 {
        self.counter.load(Ordering::Relaxed)
    }

    /// Called (from the receive thread) after each new picture.
    pub fn on_frame(&self, f: impl Fn() + Send + 'static) {
        lock(&self.notify).push(Box::new(f));
    }

    /// Publishes a picture from outside the receiver (tests, previews).
    pub fn publish_for_test(&self, frame: VideoFrame) {
        self.publish(frame);
    }

    fn publish(&self, frame: VideoFrame) {
        *lock(&self.latest) = Some(Arc::new(frame));
        self.counter.fetch_add(1, Ordering::Relaxed);
        for f in lock(&self.notify).iter() {
            f();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// Connected to the stream server; waiting for the picture.
    Connected,
    /// The first picture (or a new size).
    Video {
        width: usize,
        height: usize,
    },
    /// The streamer paused (false: resumed).
    Paused(bool),
    Ended,
    Failed(String),
}

/// The streamer's SSRCs, from their Video (op 12) state.
#[derive(Default)]
struct Ssrcs {
    audio: AtomicU32,
    video: AtomicU32,
    rtx: AtomicU32,
    /// `CODEC_H264` or `CODEC_VP8`.
    codec: AtomicU8,
}

const CODEC_H264: u8 = 0;
const CODEC_VP8: u8 = 1;

/// The codec number for a codec name Discord sent, if we can show it.
fn codec_from_name(name: &str) -> Option<u8> {
    if name.eq_ignore_ascii_case("H264") {
        Some(CODEC_H264)
    } else if name.eq_ignore_ascii_case("VP8") && crate::vp8::available() {
        Some(CODEC_VP8)
    } else {
        None
    }
}

/// Where the stream's sound goes: 48 kHz interleaved stereo samples.
pub type AudioOut = Box<dyn Fn(&[f32]) + Send>;

/// Watching a stream. Dropping it disconnects (the caller should also
/// tell the main gateway with `Client::delete_stream`).
pub struct StreamViewer {
    shared: Arc<Shared>,
    cmds: UnboundedSender<Command>,
    frames: Arc<FrameSlot>,
    _task: JoinHandle<()>,
}

impl Drop for StreamViewer {
    fn drop(&mut self) {
        let _ = self.cmds.send(Command::Stop);
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

impl StreamViewer {
    /// `streamer` is the user ID of the person streaming; their sound (if
    /// they share any) goes to `audio`.
    pub fn start(
        info: StreamInfo,
        streamer: u64,
        audio: Option<AudioOut>,
    ) -> (StreamViewer, mpsc::UnboundedReceiver<WatchEvent>) {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            keyframe_interval_ms: AtomicU32::new(0),
            dave: Mutex::new(Dave::default()),
        });
        let frames = Arc::new(FrameSlot::default());
        let (etx, erx) = mpsc::unbounded_channel();
        let (ctx, crx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run(info, streamer, shared.clone(), frames.clone(), audio, etx, crx));
        (StreamViewer { shared, cmds: ctx, frames, _task: task }, erx)
    }

    pub fn frames(&self) -> Arc<FrameSlot> {
        self.frames.clone()
    }

    pub fn stop(&self) {
        let _ = self.cmds.send(Command::Stop);
    }
}

async fn run(
    info: StreamInfo,
    streamer: u64,
    shared: Arc<Shared>,
    frames: Arc<FrameSlot>,
    audio: Option<AudioOut>,
    events: UnboundedSender<WatchEvent>,
    mut cmds: UnboundedReceiver<Command>,
) {
    let result = session(&info, streamer, &shared, &frames, audio, &events, &mut cmds).await;
    shared.stop.store(true, Ordering::Relaxed);
    let _ = events.send(match result {
        Ok(()) => WatchEvent::Ended,
        Err(e) => {
            tracing::warn!("watching failed: {e}");
            WatchEvent::Failed(e)
        }
    });
}

async fn session(
    info: &StreamInfo,
    streamer: u64,
    shared: &Arc<Shared>,
    frames: &Arc<FrameSlot>,
    audio: Option<AudioOut>,
    events: &UnboundedSender<WatchEvent>,
    cmds: &mut UnboundedReceiver<Command>,
) -> Result<(), String> {
    let mut audio = audio;
    let host = info.endpoint.trim_start_matches("wss://").trim_end_matches('/');
    let mut req = format!("wss://{host}/?v=8").into_client_request().map_err(|e| e.to_string())?;
    req.headers_mut().insert("Origin", HeaderValue::from_static("https://discord.com"));
    if let Ok(ua) = HeaderValue::from_str(&info.user_agent) {
        req.headers_mut().insert("User-Agent", ua);
    }
    let (ws, _) = timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| "connecting to the stream server timed out".to_string())?
        .map_err(|e| format!("could not connect to the stream server: {e}"))?;
    let (mut sink, mut stream) = ws.split();

    let dave_channel = info.rtc_server_id.saturating_sub(1);
    let ssrcs = Arc::new(Ssrcs::default());
    let mut seq_ack: i64 = -1;
    let mut hb_every = Duration::from_secs(13);
    let mut next_hb: Option<tokio::time::Instant> = None;
    let mut ready: Option<Ready> = None;
    let mut udp: Option<UdpSocket> = None;
    let mut started = false;
    let mut check = tokio::time::interval(Duration::from_millis(250));

    loop {
        let mut out: Vec<Out> = Vec::new();
        let hb = async {
            match next_hb {
                Some(t) => sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            msg = stream.next() => {
                let msg = match msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(format!("stream connection error: {e}")),
                    None => return Err("the stream server closed the connection".into()),
                };
                match msg {
                    WsMessage::Text(t) => {
                        let v: Value = serde_json::from_str(&t).map_err(|e| e.to_string())?;
                        if let Some(s) = v["seq"].as_i64() {
                            seq_ack = s;
                        }
                        let d = &v["d"];
                        tracing::debug!(op = ?v["op"], "watch gateway json");
                        match v["op"].as_u64().unwrap_or(u64::MAX) {
                            8 => {
                                let ms = d["heartbeat_interval"].as_f64().unwrap_or(13_750.0);
                                hb_every = Duration::from_millis(ms as u64);
                                next_hb = Some(tokio::time::Instant::now() + hb_every);
                                out.push(Out::Json(json!({ "op": 0, "d": {
                                    "server_id": info.rtc_server_id.to_string(),
                                    "user_id": info.user_id.to_string(),
                                    "session_id": info.session_id,
                                    "token": info.token,
                                    "video": true,
                                    "streams": [{ "type": "screen", "rid": "100", "quality": 100 }],
                                    "max_dave_protocol_version": davey::DAVE_PROTOCOL_VERSION,
                                }})));
                            }
                            2 => {
                                let modes: Vec<&str> = d["modes"].as_array().map(|a| a.iter().filter_map(|m| m.as_str()).collect()).unwrap_or_default();
                                if !modes.contains(&MODE) {
                                    return Err(format!("the stream server doesn't offer {MODE} encryption"));
                                }
                                let audio_ssrc = d["ssrc"].as_u64().unwrap_or(0) as u32;
                                let r = Ready {
                                    audio_ssrc, video_ssrc: 0, rtx_ssrc: 0,
                                    ip: d["ip"].as_str().unwrap_or_default().to_string(),
                                    port: d["port"].as_u64().unwrap_or(0) as u16,
                                };
                                let (socket, address, port) = discover(&r).await?;
                                udp = Some(socket);
                                let mut codecs = vec![
                                    json!({ "name": "opus", "type": "audio", "priority": 1000, "payload_type": rtp::OPUS_PT }),
                                    json!({ "name": "H264", "type": "video", "priority": 1000, "payload_type": rtp::VIDEO_PT,
                                            "rtx_payload_type": rtp::RTX_PT, "encode": false, "decode": true }),
                                ];
                                // VP8 only with libvpx, and after H.264.
                                if crate::vp8::available() {
                                    codecs.push(json!({ "name": "VP8", "type": "video", "priority": 2000, "payload_type": crate::vp8::VP8_PT,
                                                        "rtx_payload_type": crate::vp8::VP8_RTX_PT, "encode": false, "decode": true }));
                                }
                                out.push(Out::Json(json!({ "op": 1, "d": {
                                    "protocol": "udp",
                                    "data": { "address": address, "port": port, "mode": MODE },
                                    "codecs": codecs,
                                    "rtc_connection_id": uuid::Uuid::new_v4().to_string(),
                                }})));
                                ready = Some(r);
                            }
                            4 => {
                                let Some(r) = ready.as_ref() else { return Err("session described before ready".into()) };
                                if d["mode"].as_str() != Some(MODE) {
                                    return Err(format!("unexpected encryption mode {}", d["mode"]));
                                }
                                if let Some(name) = d["video_codec"].as_str() {
                                    let Some(codec) = codec_from_name(name) else {
                                        return Err(unsupported(name));
                                    };
                                    ssrcs.codec.store(codec, Ordering::Relaxed);
                                }
                                let secret: Vec<u8> = d["secret_key"].as_array().map(|a| a.iter().filter_map(|b| b.as_u64()).map(|b| b as u8).collect()).unwrap_or_default();
                                let version = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;
                                tracing::info!(version, codec = ?d["video_codec"], "watch session described");
                                {
                                    let mut dave = lock(&shared.dave);
                                    dave.version = version;
                                    reinit_dave(&mut dave, info.user_id, dave_channel, &mut out);
                                }
                                // Required before receiving video; we send none.
                                out.push(Out::Json(json!({ "op": 12, "d": {
                                    "audio_ssrc": r.audio_ssrc, "video_ssrc": 0, "rtx_ssrc": 0, "streams": [] } })));
                                out.push(Out::Json(json!({ "op": 15, "d": { "any": 100 } })));
                                if !started {
                                    started = true;
                                    let socket = udp.take().ok_or("UDP socket missing")?;
                                    let transport = Transport::new(&secret, 0).ok_or("Discord sent an unusable encryption key")?;
                                    let params = Receiver {
                                        socket, transport, own_ssrc: r.audio_ssrc, streamer,
                                        ssrcs: ssrcs.clone(), shared: shared.clone(), frames: frames.clone(), events: events.clone(),
                                        audio_out: audio.take(),
                                    };
                                    std::thread::Builder::new()
                                        .name("chinwag-watch".into())
                                        .spawn(move || receive(params))
                                        .map_err(|e| e.to_string())?;
                                    let _ = events.send(WatchEvent::Connected);
                                }
                            }
                            12 => {
                                let user = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok());
                                if user.is_some_and(|u| u != streamer) {
                                    continue;
                                }
                                let streams = d["streams"].as_array().cloned().unwrap_or_default();
                                // The best layer (screen shares normally have one).
                                let best = streams.iter().filter(|s| s["ssrc"].as_u64().unwrap_or(0) != 0)
                                    .max_by_key(|s| s["quality"].as_u64().unwrap_or(0));
                                let video = best.and_then(|s| s["ssrc"].as_u64()).or_else(|| d["video_ssrc"].as_u64()).unwrap_or(0) as u32;
                                let rtx = best.and_then(|s| s["rtx_ssrc"].as_u64()).unwrap_or(0) as u32;
                                let active = best.is_none_or(|s| s["active"].as_bool().unwrap_or(true)) && video != 0;
                                if let Some(a) = d["audio_ssrc"].as_u64().filter(|a| *a != 0) {
                                    ssrcs.audio.store(a as u32, Ordering::Relaxed);
                                }
                                tracing::info!(video, rtx, active, audio = ?d["audio_ssrc"], "streamer video state");
                                if video != 0 {
                                    ssrcs.video.store(video, Ordering::Relaxed);
                                    ssrcs.rtx.store(rtx, Ordering::Relaxed);
                                    shared.keyframe.store(true, Ordering::Relaxed);
                                    out.push(Out::Json(json!({ "op": 15, "d": { video.to_string(): 100, "any": 100 } })));
                                }
                                let was_paused = shared.paused.swap(!active, Ordering::Relaxed);
                                if was_paused != !active {
                                    let _ = events.send(WatchEvent::Paused(!active));
                                }
                            }
                            // Session update: the video codec can change mid-stream.
                            14 => {
                                if let Some(name) = d["video_codec"].as_str() {
                                    let Some(codec) = codec_from_name(name) else {
                                        return Err(unsupported(name));
                                    };
                                    tracing::info!(codec = name, "stream video codec changed");
                                    ssrcs.codec.store(codec, Ordering::Relaxed);
                                    shared.keyframe.store(true, Ordering::Relaxed);
                                }
                            }
                            11 => {
                                let mut dave = lock(&shared.dave);
                                for id in d["user_ids"].as_array().into_iter().flatten() {
                                    if let Some(id) = id.as_str().and_then(|s| s.parse().ok()) {
                                        dave.users.insert(id);
                                    }
                                }
                            }
                            13 => {
                                if let Some(id) = d["user_id"].as_str().and_then(|s| s.parse::<u64>().ok()) {
                                    lock(&shared.dave).users.remove(&id);
                                    if id == streamer {
                                        return Ok(());
                                    }
                                }
                            }
                            21 => {
                                let tid = d["transition_id"].as_u64().unwrap_or(0) as u16;
                                let pv = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                                let mut dave = lock(&shared.dave);
                                dave.pending.insert(tid, pv);
                                if tid == 0 {
                                    execute_transition(&mut dave, tid);
                                } else {
                                    if pv == 0 && let Some(s) = dave.session.as_mut() {
                                        s.set_passthrough_mode(true, Some(120));
                                    }
                                    out.push(Out::Json(json!({ "op": 23, "d": { "transition_id": tid } })));
                                }
                            }
                            22 => {
                                let tid = d["transition_id"].as_u64().unwrap_or(0) as u16;
                                execute_transition(&mut lock(&shared.dave), tid);
                                shared.keyframe.store(true, Ordering::Relaxed);
                            }
                            24 if d["epoch"].as_u64() == Some(1) => {
                                let mut dave = lock(&shared.dave);
                                dave.version = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                                reinit_dave(&mut dave, info.user_id, dave_channel, &mut out);
                            }
                            _ => {}
                        }
                    }
                    WsMessage::Binary(b) if b.len() >= 3 => {
                        seq_ack = u16::from_be_bytes([b[0], b[1]]) as i64;
                        let mut dave = lock(&shared.dave);
                        handle_binary(&mut dave, b[2], &b[3..], info.user_id, dave_channel, &mut out);
                        if matches!(b[2], 29 | 30) {
                            shared.keyframe.store(true, Ordering::Relaxed);
                        }
                    }
                    WsMessage::Close(frame) => {
                        let (code, reason) = frame.map(|f| (u16::from(f.code), f.reason.to_string())).unwrap_or((0, String::new()));
                        return Err(format!("the stream server closed the connection ({code} {reason})"));
                    }
                    _ => {}
                }
            }
            _ = hb => {
                let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
                out.push(Out::Json(json!({ "op": 3, "d": { "t": t, "seq_ack": seq_ack } })));
                next_hb = Some(tokio::time::Instant::now() + hb_every);
            }
            cmd = cmds.recv() => match cmd {
                None | Some(Command::Stop) => {
                    let _ = sink.close().await;
                    return Ok(());
                }
                Some(Command::Pause(_)) => {}
            },
            _ = check.tick() => {
                if started && shared.stop.load(Ordering::Relaxed) {
                    let _ = sink.close().await;
                    return Ok(());
                }
            }
        }
        for o in out {
            let msg = match o {
                Out::Json(v) => WsMessage::text(v.to_string()),
                Out::Binary(b) => WsMessage::binary(b),
            };
            sink.send(msg).await.map_err(|e| format!("stream send failed: {e}"))?;
        }
    }
}

fn unsupported(codec: &str) -> String {
    if codec.eq_ignore_ascii_case("VP8") {
        "this stream uses VP8 video; install libvpx to watch it".into()
    } else {
        format!("this stream uses {codec} video, which chinwag can't show yet")
    }
}

/// Decodes whichever codec the stream uses.
enum Decoder {
    H264(openh264::decoder::Decoder),
    Vp8(crate::vp8::Vp8Decoder),
}

impl Decoder {
    fn new(codec: u8) -> Result<Self, String> {
        Ok(match codec {
            CODEC_VP8 => Decoder::Vp8(crate::vp8::Vp8Decoder::new()?),
            _ => Decoder::H264(openh264::decoder::Decoder::new().map_err(|e| format!("H.264 decoder: {e}"))?),
        })
    }

    fn codec(&self) -> u8 {
        match self {
            Decoder::H264(_) => CODEC_H264,
            Decoder::Vp8(_) => CODEC_VP8,
        }
    }

    /// The frame (from RTP payloads) as (width, height, RGBA), after DAVE.
    fn assemble(&self, payloads: &[Vec<u8>]) -> Vec<u8> {
        match self {
            Decoder::H264(_) => h264_frame(payloads),
            Decoder::Vp8(_) => crate::vp8::vp8_frame(payloads),
        }
    }

    fn decode(&mut self, frame: &[u8]) -> Result<Option<(usize, usize, Vec<u8>)>, String> {
        match self {
            Decoder::H264(d) => match d.decode(frame) {
                Ok(Some(yuv)) => {
                    let (w, h) = yuv.dimensions();
                    let mut rgba = vec![0u8; w * h * 4];
                    yuv.write_rgba8(&mut rgba);
                    Ok(Some((w, h, rgba)))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e.to_string()),
            },
            Decoder::Vp8(d) => d.decode(frame),
        }
    }
}

struct Receiver {
    socket: UdpSocket,
    transport: Transport,
    own_ssrc: u32,
    streamer: u64,
    ssrcs: Arc<Ssrcs>,
    shared: Arc<Shared>,
    frames: Arc<FrameSlot>,
    events: UnboundedSender<WatchEvent>,
    audio_out: Option<AudioOut>,
}

const KEYFRAME_REQUEST_EVERY: Duration = Duration::from_millis(1000);
const REPORT_EVERY: Duration = Duration::from_secs(5);

impl Receiver {
    fn send_rtcp(&mut self, header: &[u8], body: &[u8]) {
        let pkt = self.transport.seal(header, body);
        if let Err(e) = self.socket.send(&pkt) {
            tracing::debug!("RTCP send failed: {e}");
        }
    }
}

/// The receive thread: UDP -> decrypt -> reorder -> H.264 -> DAVE -> decode.
fn receive(mut r: Receiver) {
    let _ = r.socket.set_read_timeout(Some(Duration::from_millis(20)));
    let mut decoder = match Decoder::new(r.ssrcs.codec.load(Ordering::Relaxed)) {
        Ok(d) => d,
        Err(e) => {
            let _ = r.events.send(WatchEvent::Failed(e));
            return;
        }
    };
    let mut asm = Assembler::default();
    let mut buf = vec![0u8; 2048];
    let mut opus = opus2::Decoder::new(crate::audio::RATE, opus2::Channels::Stereo).ok();
    let mut pcm = vec![0f32; 5760 * 2];
    let mut last_audio_seq: Option<u16> = None;
    let mut last_pli: Option<Instant> = None;
    let mut last_report = Instant::now();
    let mut size = (0usize, 0usize);
    let mut decoded_any = false;
    let mut current_video = 0u32;
    let (mut received, mut decoded, mut dropped) = (0u64, 0u64, 0u64);
    let mut last_log = Instant::now();

    while !r.shared.stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        let video = r.ssrcs.video.load(Ordering::Relaxed);
        if video != current_video {
            // A new (or first) video SSRC: start over.
            current_video = video;
            asm = Assembler::default();
        }
        let codec = r.ssrcs.codec.load(Ordering::Relaxed);
        if codec != decoder.codec() {
            match Decoder::new(codec) {
                Ok(d) => decoder = d,
                Err(e) => {
                    let _ = r.events.send(WatchEvent::Failed(e));
                    return;
                }
            }
            asm = Assembler::default();
            r.shared.keyframe.store(true, Ordering::Relaxed);
        }
        // Keyframe requests: at the start, after losses, and after DAVE changes.
        let want_key = r.shared.keyframe.load(Ordering::Relaxed) || !decoded_any;
        if video != 0 && want_key && last_pli.is_none_or(|t| now.duration_since(t) >= KEYFRAME_REQUEST_EVERY) {
            last_pli = Some(now);
            r.shared.keyframe.store(false, Ordering::Relaxed);
            let (h, b) = rtp::rtcp_pli(r.own_ssrc, video);
            r.send_rtcp(&h, &b);
            tracing::debug!("requested a keyframe");
        }
        if now.duration_since(last_report) >= REPORT_EVERY {
            last_report = now;
            let h = rtp::rtcp_receiver_report(r.own_ssrc);
            r.send_rtcp(&h, &[]);
        }
        if video != 0 {
            let lost = asm.nacks(now);
            if !lost.is_empty() {
                let (h, b) = rtp::rtcp_nack(r.own_ssrc, video, &lost);
                r.send_rtcp(&h, &b);
            }
        }
        if now.duration_since(last_log) >= Duration::from_secs(10) {
            last_log = now;
            tracing::info!(received, decoded, dropped, "watch stats");
        }

        let n = match r.socket.recv(&mut buf) {
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => continue,
            Err(e) => {
                let _ = r.events.send(WatchEvent::Failed(format!("stream socket closed: {e}")));
                return;
            }
        };
        let pkt = &buf[..n];
        if rtp::is_rtcp(pkt) {
            continue;
        }
        let Some(h) = rtp::parse_rtp(pkt) else { continue };
        let audio = r.ssrcs.audio.load(Ordering::Relaxed);
        if audio != 0 && h.ssrc == audio {
            let (Some(out), Some(dec)) = (r.audio_out.as_ref(), opus.as_mut()) else { continue };
            let Some(plain) = r.transport.open(pkt, h.clear_len) else { continue };
            let Some(payload) = rtp::rtp_payload(&h, &plain) else { continue };
            // Late or duplicate packets are dropped; short gaps are concealed.
            if let Some(last) = last_audio_seq {
                let gap = h.seq.wrapping_sub(last);
                if gap == 0 || gap > 0x8000 {
                    continue;
                }
                for _ in 1..gap.min(4) {
                    if let Ok(n) = dec.decode_float(&[], &mut pcm, false) {
                        out(&pcm[..n * 2]);
                    }
                }
            }
            last_audio_seq = Some(h.seq);
            let Some(frame) = dave_decrypt(&r.shared, r.streamer, MediaType::AUDIO, payload.to_vec()) else {
                continue;
            };
            match dec.decode_float(&frame, &mut pcm, false) {
                Ok(n) => out(&pcm[..n * 2]),
                Err(e) => tracing::debug!("Opus decode error: {e}"),
            }
            continue;
        }
        if video == 0 || (h.ssrc != video && h.ssrc != r.ssrcs.rtx.load(Ordering::Relaxed)) {
            continue; // not mapped yet
        }
        let Some(plain) = r.transport.open(pkt, h.clear_len) else {
            dropped += 1;
            continue;
        };
        let Some(payload) = rtp::rtp_payload(&h, &plain) else { continue };
        received += 1;
        if h.ssrc == video {
            asm.push(h.seq, h.ts, h.marker, payload.to_vec());
        } else if payload.len() > 2 {
            // RTX: the original sequence number, then the original payload.
            let orig = u16::from_be_bytes([payload[0], payload[1]]);
            asm.push(orig, h.ts, h.marker, payload[2..].to_vec());
        }

        loop {
            match asm.pop(Instant::now()) {
                Pop::Nothing => break,
                Pop::Lost => r.shared.keyframe.store(true, Ordering::Relaxed),
                Pop::Frame { payloads, .. } => {
                    let assembled = decoder.assemble(&payloads);
                    let Some(frame) = dave_decrypt(&r.shared, r.streamer, MediaType::VIDEO, assembled) else {
                        dropped += 1;
                        r.shared.keyframe.store(true, Ordering::Relaxed);
                        continue;
                    };
                    match decoder.decode(&frame) {
                        Ok(Some((w, h, rgba))) => {
                            decoded += 1;
                            decoded_any = true;
                            if (w, h) != size {
                                size = (w, h);
                                let _ = r.events.send(WatchEvent::Video { width: w, height: h });
                            }
                            r.frames.publish(VideoFrame { width: w, height: h, rgba });
                        }
                        Ok(None) => {}
                        Err(e) => {
                            tracing::debug!("video decode error: {e}");
                            r.shared.keyframe.store(true, Ordering::Relaxed);
                        }
                    }
                }
            }
        }
    }
}

/// Removes DAVE end-to-end encryption from a frame. Unencrypted frames
/// (no DAVE marker) pass through, as during protocol transitions.
fn dave_decrypt(shared: &Shared, streamer: u64, kind: MediaType, frame: Vec<u8>) -> Option<Vec<u8>> {
    if !frame.ends_with(&[0xFA, 0xFA]) {
        return Some(frame);
    }
    let mut dave = lock(&shared.dave);
    let session = dave.session.as_mut().filter(|s| s.is_ready())?;
    match session.decrypt(streamer, kind, &frame) {
        Ok(f) => Some(f),
        Err(e) => {
            tracing::debug!("DAVE {kind:?} decryption failed: {e:?}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoder::H264Encoder;
    use crate::source::{FrameSource, TestPattern};

    /// Our own sender pipeline into the receive thread over loopback UDP,
    /// with one packet held back until the receiver NACKs it.
    #[test]
    fn loopback_receive_decodes_and_nacks() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.connect(tx_sock.local_addr().unwrap()).unwrap();
        tx_sock.connect(rx_sock.local_addr().unwrap()).unwrap();
        let key = [5u8; 32];
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            keyframe_interval_ms: AtomicU32::new(0),
            dave: Mutex::new(Dave::default()),
        });
        let frames = Arc::new(FrameSlot::default());
        let ssrcs = Arc::new(Ssrcs::default());
        ssrcs.video.store(1000, Ordering::Relaxed);
        ssrcs.rtx.store(1001, Ordering::Relaxed);
        ssrcs.audio.store(999, Ordering::Relaxed);
        let heard: Arc<Mutex<Vec<f32>>> = Arc::default();
        let h2 = heard.clone();
        let (etx, mut erx) = mpsc::unbounded_channel();
        let recv = Receiver {
            socket: rx_sock,
            transport: Transport::new(&key, 0).unwrap(),
            own_ssrc: 7,
            streamer: 1,
            ssrcs,
            shared: shared.clone(),
            frames: frames.clone(),
            events: etx,
            audio_out: Some(Box::new(move |pcm: &[f32]| lock(&h2).extend_from_slice(pcm))),
        };
        let handle = std::thread::spawn(move || receive(recv));
        let mut opus_enc =
            opus2::Encoder::new(crate::audio::RATE, opus2::Channels::Stereo, opus2::Application::Audio).unwrap();
        let mut tone = crate::audio::TestTone::new();
        let mut tone_pcm = vec![0f32; crate::audio::FRAME_SAMPLES];
        let mut opus_buf = vec![0u8; 4000];

        let mut tx = Transport::new(&key, 100).unwrap();
        let rx_check = Transport::new(&key, 0).unwrap();
        let mut enc = H264Encoder::new(320, 180, 30, 500_000).unwrap();
        let mut pattern = TestPattern::new(320, 180);
        let mut seq = 65_500u16; // wraps during the test
        let mut held: Option<(u16, u32, bool, Vec<u8>)> = None;
        let mut sent_held = false;
        let mut got_pli = false;
        let mut force_key = true;
        let _ = tx_sock.set_read_timeout(Some(Duration::from_millis(5)));
        let mut fb = [0u8; 512];
        for i in 0..40u32 {
            let (bits, _) = enc.encode(&pattern.frame().unwrap(), std::mem::take(&mut force_key)).unwrap();
            let chunks = rtp::packetize_h264(&rtp::split_annexb(&bits), 300);
            let last = chunks.len() - 1;
            for (k, c) in chunks.into_iter().enumerate() {
                seq = seq.wrapping_add(1);
                let ts = i * 3000;
                if i == 10 && k == 0 && held.is_none() {
                    held = Some((seq, ts, k == last, c));
                    continue; // "lost"
                }
                let pkt = rtp::video_packet(&mut tx, k == last, seq, ts, 1000, &c);
                tx_sock.send(&pkt).unwrap();
            }
            // 30 ms of video per loop: send a bit over one 20 ms audio frame.
            for a in 0..2u32 {
                if a == 1 && i % 2 == 0 {
                    continue;
                }
                use crate::audio::AudioSource;
                tone.read(&mut tone_pcm);
                let n = opus_enc.encode_float(&tone_pcm, &mut opus_buf).unwrap();
                let aseq = (i * 2 + a) as u16;
                let pkt = rtp::audio_packet(&mut tx, aseq, aseq as u32 * 960, 999, &opus_buf[..n]);
                tx_sock.send(&pkt).unwrap();
            }
            // Answer feedback: PLI noted, NACK answered with RTX.
            while let Ok(n) = tx_sock.recv(&mut fb) {
                let Some(plain) = rx_check.open(&fb[..n], 8) else { continue };
                for f in rtp::parse_rtcp(&plain, 1000) {
                    match f {
                        rtp::Feedback::Keyframe => {
                            got_pli = true;
                            force_key = true;
                        }
                        rtp::Feedback::Nack(lost) => {
                            if let Some((s, ts, m, c)) = held.as_ref().filter(|h| lost.contains(&h.0)) {
                                let pkt = rtp::rtx_packet(&mut tx, *m, 1, *ts, 1001, *s, c);
                                tx_sock.send(&pkt).unwrap();
                                sent_held = true;
                            }
                        }
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        std::thread::sleep(Duration::from_millis(100));
        shared.stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let f = frames.latest().expect("decoded a picture");
        assert_eq!((f.width, f.height), (320, 180));
        assert!(frames.counter() >= 35, "frames decoded: {}", frames.counter());
        assert!(got_pli, "asked for a keyframe at the start");
        assert!(sent_held, "the held-back packet was NACKed and resent");
        assert_eq!(erx.try_recv().ok(), Some(WatchEvent::Video { width: 320, height: 180 }));
        let heard = lock(&heard);
        assert!(heard.len() > 960 * 2 * 40, "stream sound decoded: {} samples", heard.len());
        assert!(heard.iter().any(|s| s.abs() > 0.1), "the tone is audible");
    }

    #[test]
    fn loopback_vp8_stream() {
        if !crate::vp8::available() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("chinwag-vp8-loop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ivf = dir.join("t.ivf");
        let ok = std::process::Command::new("ffmpeg")
            .args(["-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=30"])
            .args(["-frames:v", "30", "-c:v", "libvpx", "-b:v", "500k", "-g", "10"])
            .arg(&ivf)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return;
        }
        let data = std::fs::read(&ivf).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.connect(tx_sock.local_addr().unwrap()).unwrap();
        tx_sock.connect(rx_sock.local_addr().unwrap()).unwrap();
        let key = [6u8; 32];
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            keyframe: AtomicBool::new(true),
            keyframe_interval_ms: AtomicU32::new(0),
            dave: Mutex::new(Dave::default()),
        });
        let frames = Arc::new(FrameSlot::default());
        let ssrcs = Arc::new(Ssrcs::default());
        ssrcs.video.store(2000, Ordering::Relaxed);
        ssrcs.codec.store(CODEC_VP8, Ordering::Relaxed);
        let (etx, _erx) = mpsc::unbounded_channel();
        let recv = Receiver {
            socket: rx_sock,
            transport: Transport::new(&key, 0).unwrap(),
            own_ssrc: 7,
            streamer: 1,
            ssrcs,
            shared: shared.clone(),
            frames: frames.clone(),
            events: etx,
            audio_out: None,
        };
        let handle = std::thread::spawn(move || receive(recv));
        let mut tx = Transport::new(&key, 50).unwrap();
        let mut seq = 10u16;
        let mut off = u16::from_le_bytes([data[6], data[7]]) as usize;
        let mut i = 0u32;
        while off + 12 <= data.len() {
            let len = u32::from_le_bytes(data[off..off + 4].try_into().unwrap()) as usize;
            let chunks = crate::vp8::packetize_vp8(&data[off + 12..off + 12 + len], 300, i as u16);
            off += 12 + len;
            let last = chunks.len() - 1;
            for (k, c) in chunks.into_iter().enumerate() {
                seq = seq.wrapping_add(1);
                let pkt = rtp::video_packet(&mut tx, k == last, seq, i * 3000, 2000, &c);
                tx_sock.send(&pkt).unwrap();
            }
            i += 1;
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(100));
        shared.stop.store(true, Ordering::Relaxed);
        handle.join().unwrap();
        let f = frames.latest().expect("decoded VP8 pictures");
        assert_eq!((f.width, f.height), (320, 180));
        // The first frame is skipped (no frame boundary seen yet); keyframes
        // every 10 frames let decoding start soon after.
        assert!(frames.counter() >= 15, "decoded {}", frames.counter());
    }
}
