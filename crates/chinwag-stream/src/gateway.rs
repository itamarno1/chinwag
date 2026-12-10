//! The stream's voice-gateway connection (v8): handshake, UDP setup,
//! heartbeats and DAVE (MLS) group management. Video itself is sent by the
//! media thread once the session is described.

use crate::audio::AudioSource;
use crate::media::{self, MediaParams};
use crate::rtp;
use crate::source::{FrameSource, fit_size};
use crate::{Command, Dave, Shared, StreamEvent, StreamInfo, StreamSettings, lock};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::num::NonZeroU16;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

pub(crate) const MODE: &str = "aead_aes256_gcm_rtpsize";

pub(crate) enum Out {
    Json(Value),
    Binary(Vec<u8>),
}

pub(crate) struct Ready {
    pub audio_ssrc: u32,
    pub video_ssrc: u32,
    pub rtx_ssrc: u32,
    pub ip: String,
    pub port: u16,
}

pub(crate) async fn run(
    info: StreamInfo,
    settings: StreamSettings,
    shared: Arc<Shared>,
    source: Box<dyn FrameSource>,
    audio: Option<Box<dyn AudioSource>>,
    events: UnboundedSender<StreamEvent>,
    mut cmds: UnboundedReceiver<Command>,
) {
    let result = session(&info, settings, &shared, source, audio, &events, &mut cmds).await;
    shared.stop.store(true, Ordering::Relaxed);
    match result {
        Ok(()) => {
            let _ = events.send(StreamEvent::Ended);
        }
        Err(e) => {
            tracing::warn!("stream connection failed: {e}");
            let _ = events.send(StreamEvent::Failed(e));
        }
    }
}

fn video_state(r: &Ready, active: bool, w: usize, h: usize, s: &StreamSettings) -> Value {
    json!({ "op": 12, "d": {
        "audio_ssrc": r.audio_ssrc,
        "video_ssrc": r.video_ssrc,
        "rtx_ssrc": r.rtx_ssrc,
        "streams": [{
            "type": "video", "rid": "100", "ssrc": r.video_ssrc, "rtx_ssrc": r.rtx_ssrc,
            "active": active, "quality": 100,
            "max_bitrate": s.bitrate_bps, "max_framerate": s.fps,
            "max_resolution": { "type": "fixed", "width": w, "height": h },
        }],
    }})
}

/// Speaking state for the stream's audio SSRC (SOUNDSHARE while audio is on).
fn speaking(r: &Ready, on: bool) -> Value {
    json!({ "op": 5, "d": { "speaking": if on { rtp::SOUNDSHARE } else { 0 }, "delay": 0, "ssrc": r.audio_ssrc } })
}

fn cleared_video(r: &Ready) -> Value {
    json!({ "op": 12, "d": { "audio_ssrc": r.audio_ssrc, "video_ssrc": 0, "rtx_ssrc": 0, "streams": [] } })
}

async fn session(
    info: &StreamInfo,
    settings: StreamSettings,
    shared: &Arc<Shared>,
    source: Box<dyn FrameSource>,
    audio: Option<Box<dyn AudioSource>>,
    events: &UnboundedSender<StreamEvent>,
    cmds: &mut UnboundedReceiver<Command>,
) -> Result<(), String> {
    let has_audio = audio.is_some();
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

    let (src_w, src_h) = source.size();
    let (width, height) = fit_size(src_w, src_h, settings.max_width, settings.max_height);
    let mut source = Some(source);
    let dave_channel = info.rtc_server_id.saturating_sub(1);
    let mut seq_ack: i64 = -1;
    let mut hb_every = Duration::from_secs(13);
    let mut next_hb: Option<Instant> = None;
    let mut ready: Option<Ready> = None;
    let mut udp: Option<std::net::UdpSocket> = None;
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
                        tracing::debug!(op = ?v["op"], "stream gateway json");
                        match v["op"].as_u64().unwrap_or(u64::MAX) {
                            8 => {
                                let ms = d["heartbeat_interval"].as_f64().unwrap_or(13_750.0);
                                hb_every = Duration::from_millis(ms as u64);
                                next_hb = Some(Instant::now() + hb_every);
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
                                let first = &d["streams"][0];
                                let video_ssrc = first["ssrc"].as_u64().map(|s| s as u32).unwrap_or(audio_ssrc + 1);
                                let rtx_ssrc = first["rtx_ssrc"].as_u64().map(|s| s as u32).unwrap_or(video_ssrc + 1);
                                let r = Ready {
                                    audio_ssrc, video_ssrc, rtx_ssrc,
                                    ip: d["ip"].as_str().unwrap_or_default().to_string(),
                                    port: d["port"].as_u64().unwrap_or(0) as u16,
                                };
                                let (socket, address, port) = discover(&r).await?;
                                udp = Some(socket);
                                tracing::info!(video_ssrc, rtx_ssrc, "stream ready");
                                out.push(Out::Json(json!({ "op": 1, "d": {
                                    "protocol": "udp",
                                    "data": { "address": address, "port": port, "mode": MODE },
                                    "codecs": [
                                        { "name": "opus", "type": "audio", "priority": 1000, "payload_type": rtp::OPUS_PT },
                                        { "name": "H264", "type": "video", "priority": 1000, "payload_type": rtp::VIDEO_PT,
                                          "rtx_payload_type": rtp::RTX_PT, "encode": true, "decode": true },
                                    ],
                                    "rtc_connection_id": uuid::Uuid::new_v4().to_string(),
                                }})));
                                ready = Some(r);
                            }
                            4 => {
                                let Some(r) = ready.as_ref() else { return Err("session described before ready".into()) };
                                if d["mode"].as_str() != Some(MODE) {
                                    return Err(format!("unexpected encryption mode {}", d["mode"]));
                                }
                                if let Some(codec) = d["video_codec"].as_str().filter(|c| !c.eq_ignore_ascii_case("H264")) {
                                    return Err(format!("Discord asked for {codec} video, which chinwag can't encode yet"));
                                }
                                let secret: Vec<u8> = d["secret_key"].as_array().map(|a| a.iter().filter_map(|b| b.as_u64()).map(|b| b as u8).collect()).unwrap_or_default();
                                if let Some(ms) = d["keyframe_interval"].as_u64() {
                                    shared.keyframe_interval_ms.store(ms as u32, Ordering::Relaxed);
                                }
                                let version = d["dave_protocol_version"].as_u64().unwrap_or(0) as u16;
                                tracing::info!(version, codec = ?d["video_codec"], "stream session described");
                                {
                                    let mut dave = lock(&shared.dave);
                                    dave.version = version;
                                    reinit_dave(&mut dave, info.user_id, dave_channel, &mut out);
                                }
                                out.push(Out::Json(video_state(r, true, width, height, &settings)));
                                if has_audio {
                                    out.push(Out::Json(speaking(r, true)));
                                }
                                if !started {
                                    started = true;
                                    let socket = udp.take().ok_or("UDP socket missing")?;
                                    let params = MediaParams {
                                        socket, secret, audio_ssrc: r.audio_ssrc, video_ssrc: r.video_ssrc, rtx_ssrc: r.rtx_ssrc,
                                        width, height, fps: settings.fps, bitrate: settings.bitrate_bps,
                                    };
                                    let src = source.take().ok_or("frame source missing")?;
                                    media::spawn(params, shared.clone(), src, audio.take(), events.clone());
                                    let _ = events.send(StreamEvent::Connected { width, height });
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
                                }
                            }
                            14 => {
                                if let Some(ms) = d["keyframe_interval"].as_u64() {
                                    shared.keyframe_interval_ms.store(ms as u32, Ordering::Relaxed);
                                }
                            }
                            15 => tracing::debug!("media sink wants: {d}"),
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
                                // New keys: give viewers a fresh keyframe.
                                shared.keyframe.store(true, Ordering::Relaxed);
                            }
                            24
                                if d["epoch"].as_u64() == Some(1) => {
                                    let mut dave = lock(&shared.dave);
                                    dave.version = d["protocol_version"].as_u64().unwrap_or(0) as u16;
                                    reinit_dave(&mut dave, info.user_id, dave_channel, &mut out);
                                }
                            _ => {}
                        }
                    }
                    WsMessage::Binary(b) if b.len() >= 3 => {
                        seq_ack = u16::from_be_bytes([b[0], b[1]]) as i64;
                        tracing::debug!(op = b[2], len = b.len(), "stream gateway binary");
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
                next_hb = Some(Instant::now() + hb_every);
            }
            cmd = cmds.recv() => match cmd {
                Some(Command::Pause(p)) => {
                    shared.paused.store(p, Ordering::Relaxed);
                    if !p {
                        shared.keyframe.store(true, Ordering::Relaxed);
                    }
                    if let Some(r) = ready.as_ref() {
                        out.push(Out::Json(video_state(r, !p, width, height, &settings)));
                        if has_audio {
                            out.push(Out::Json(speaking(r, !p)));
                        }
                    }
                }
                None | Some(Command::Stop) => {
                    if let Some(r) = ready.as_ref() {
                        let _ = sink.send(WsMessage::text(cleared_video(r).to_string())).await;
                    }
                    let _ = sink.close().await;
                    return Ok(());
                }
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

/// UDP socket plus IP discovery; returns our public address as Discord sees it.
pub(crate) async fn discover(r: &Ready) -> Result<(std::net::UdpSocket, String, u16), String> {
    let socket = tokio::net::UdpSocket::bind("0.0.0.0:0").await.map_err(|e| e.to_string())?;
    socket.connect((r.ip.as_str(), r.port)).await.map_err(|e| format!("UDP connect failed: {e}"))?;
    let request = rtp::ip_discovery_request(r.audio_ssrc);
    let mut buf = [0u8; 128];
    for _ in 0..3 {
        socket.send(&request).await.map_err(|e| e.to_string())?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(2), socket.recv(&mut buf)).await
            && let Some((ip, port)) = rtp::ip_discovery_response(&buf[..n])
        {
            let std_socket = socket.into_std().map_err(|e| e.to_string())?;
            std_socket.set_nonblocking(false).map_err(|e| e.to_string())?;
            return Ok((std_socket, ip, port));
        }
    }
    Err("no answer to UDP IP discovery (is UDP blocked?)".into())
}

pub(crate) fn reinit_dave(dave: &mut Dave, user_id: u64, channel_id: u64, out: &mut Vec<Out>) {
    match NonZeroU16::new(dave.version) {
        Some(v) => {
            let result = match dave.session.as_mut() {
                Some(s) => s.reinit(v, user_id, channel_id, None).map_err(|e| format!("{e:?}")),
                None => match davey::DaveSession::new(v, user_id, channel_id, None) {
                    Ok(s) => {
                        dave.session = Some(s);
                        Ok(())
                    }
                    Err(e) => Err(format!("{e:?}")),
                },
            };
            if let Err(e) = result {
                tracing::warn!("DAVE init failed: {e}");
                return;
            }
            match dave.session.as_mut().map(|s| s.create_key_package()) {
                Some(Ok(kp)) => {
                    let mut msg = vec![26u8];
                    msg.extend_from_slice(&kp);
                    out.push(Out::Binary(msg));
                }
                Some(Err(e)) => tracing::warn!("DAVE key package failed: {e:?}"),
                None => {}
            }
        }
        None => {
            if let Some(s) = dave.session.as_mut() {
                let _ = s.reset();
                s.set_passthrough_mode(true, Some(10));
            }
        }
    }
}

pub(crate) fn execute_transition(dave: &mut Dave, tid: u16) {
    let Some(new_version) = dave.pending.remove(&tid) else {
        tracing::debug!("unknown DAVE transition {tid}");
        return;
    };
    let old = dave.version;
    dave.version = new_version;
    if tid > 0
        && old == 0
        && new_version != 0
        && let Some(s) = dave.session.as_mut()
    {
        s.set_passthrough_mode(true, Some(10));
    }
}

pub(crate) fn handle_binary(
    dave: &mut Dave,
    op: u8,
    payload: &[u8],
    user_id: u64,
    channel_id: u64,
    out: &mut Vec<Out>,
) {
    match op {
        25 => {
            if let Some(s) = dave.session.as_mut()
                && let Err(e) = s.set_external_sender(payload)
            {
                tracing::warn!("DAVE external sender: {e:?}");
            }
        }
        27 if !payload.is_empty() => {
            let kind = if payload[0] == 1 {
                davey::ProposalsOperationType::REVOKE
            } else {
                davey::ProposalsOperationType::APPEND
            };
            let mut expected: Vec<u64> = dave.users.iter().copied().collect();
            expected.push(user_id);
            let result = dave.session.as_mut().map(|s| s.process_proposals(kind, &payload[1..], Some(&expected)));
            match result {
                Some(Ok(Some(cw))) => {
                    let mut msg = vec![28u8];
                    msg.extend_from_slice(&cw.commit);
                    if let Some(w) = &cw.welcome {
                        msg.extend_from_slice(w);
                    }
                    out.push(Out::Binary(msg));
                }
                Some(Err(e)) => tracing::warn!("DAVE proposals: {e:?}"),
                _ => {}
            }
        }
        29 | 30 if payload.len() >= 2 => {
            let tid = u16::from_be_bytes([payload[0], payload[1]]);
            let result = dave.session.as_mut().map(|s| {
                if op == 29 {
                    s.process_commit(&payload[2..]).map_err(|e| format!("{e:?}"))
                } else {
                    s.process_welcome(&payload[2..]).map_err(|e| format!("{e:?}"))
                }
            });
            match result {
                Some(Ok(())) => {
                    if tid != 0 {
                        let v = dave.version;
                        dave.pending.insert(tid, v);
                        out.push(Out::Json(json!({ "op": 23, "d": { "transition_id": tid } })));
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!("DAVE {} failed: {e}", if op == 29 { "commit" } else { "welcome" });
                    out.push(Out::Json(json!({ "op": 31, "d": { "transition_id": tid } })));
                    reinit_dave(dave, user_id, channel_id, out);
                }
                None => {}
            }
        }
        _ => {}
    }
}
