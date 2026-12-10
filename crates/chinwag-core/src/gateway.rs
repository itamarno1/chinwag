//! Gateway connection: zlib-stream transport, heartbeating, identify/resume
//! and automatic reconnects.

use crate::http::Http;
use crate::model::Ready;
use crate::store::{Store, Update};
use crate::{Event, lock_write};
use flate2::{Decompress, FlushDecompress};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

pub const GATEWAY_URL: &str = "wss://gateway.discord.gg";
const QUERY: &str = "/?encoding=json&v=9&compress=zlib-stream";

/// Capability flags sent by the official web client (see Userdoccers).
pub const CAPABILITIES: u64 = 1_734_653;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Commands from the `Client` to the gateway task.
pub(crate) enum Command {
    Send(Value),
    Shutdown,
}

#[derive(Deserialize)]
struct Payload {
    op: u8,
    #[serde(default)]
    d: Option<Box<RawValue>>,
    #[serde(default)]
    s: Option<u64>,
    #[serde(default)]
    t: Option<String>,
}

enum Outcome {
    Shutdown,
    Fatal(String),
    Retry { resume: bool, reason: String },
}

struct Session {
    id: String,
    resume_url: String,
}

/// Shared zlib inflate context for the whole connection (zlib-stream).
struct Inflater {
    z: Decompress,
    buf: Vec<u8>,
}

impl Inflater {
    fn new() -> Self {
        Self { z: Decompress::new(true), buf: Vec::new() }
    }

    /// Returns a full payload once a frame ending in the Z_SYNC_FLUSH suffix arrives.
    fn push(&mut self, data: &[u8]) -> Result<Option<Vec<u8>>, String> {
        self.buf.extend_from_slice(data);
        if !self.buf.ends_with(&[0, 0, 0xff, 0xff]) {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(self.buf.len() * 4 + 1024);
        let mut pos = 0;
        loop {
            if out.len() == out.capacity() {
                out.reserve(out.capacity().max(64 * 1024));
            }
            let (in0, out0) = (self.z.total_in(), self.z.total_out());
            self.z
                .decompress_vec(&self.buf[pos..], &mut out, FlushDecompress::Sync)
                .map_err(|e| format!("zlib: {e}"))?;
            let consumed = (self.z.total_in() - in0) as usize;
            let produced = self.z.total_out() - out0;
            pos += consumed;
            let out_full = out.len() == out.capacity();
            if !out_full && (pos >= self.buf.len() || (consumed == 0 && produced == 0)) {
                break;
            }
        }
        self.buf.clear();
        Ok(Some(out))
    }
}

fn jitter_fraction() -> f64 {
    (uuid::Uuid::new_v4().as_u128() % 10_000) as f64 / 10_000.0
}

fn backoff(failures: u32) -> Duration {
    let base = 2u64.saturating_pow(failures.saturating_sub(1)).min(60);
    Duration::from_millis(base * 1000 + (jitter_fraction() * 2000.0) as u64)
}

pub(crate) async fn run(
    http: Http,
    store: Arc<RwLock<Store>>,
    events: mpsc::UnboundedSender<Event>,
    mut cmds: mpsc::UnboundedReceiver<Command>,
) {
    let mut session: Option<Session> = None;
    let mut seq: Option<u64> = None;
    let mut failures = 0u32;
    loop {
        let base = session.as_ref().map_or(GATEWAY_URL, |s| s.resume_url.as_str()).to_string();
        let _ = events.send(Event::Connecting);
        let outcome = match connect(&base, &http).await {
            Ok(ws) => {
                let mut ctx = Ctx {
                    http: &http,
                    store: &store,
                    events: &events,
                    session: &mut session,
                    seq: &mut seq,
                    failures: &mut failures,
                };
                run_session(ws, &mut ctx, &mut cmds).await
            }
            Err(reason) => Outcome::Retry { resume: true, reason },
        };
        match outcome {
            Outcome::Shutdown => return,
            Outcome::Fatal(msg) => {
                tracing::error!("gateway fatal: {msg}");
                let _ = events.send(Event::Fatal(msg));
                return;
            }
            Outcome::Retry { resume, reason } => {
                if !resume {
                    session = None;
                    seq = None;
                }
                failures += 1;
                let delay = backoff(failures);
                tracing::warn!(?delay, resume, "gateway disconnected: {reason}");
                let _ = events.send(Event::Disconnected { reason, retry_in: delay });
                let wait = sleep(delay);
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        _ = &mut wait => break,
                        cmd = cmds.recv() => match cmd {
                            None | Some(Command::Shutdown) => return,
                            Some(Command::Send(_)) => {} // dropped while offline
                        },
                    }
                }
            }
        }
    }
}

async fn connect(base: &str, http: &Http) -> Result<Ws, String> {
    let url = format!("{}{QUERY}", base.trim_end_matches('/'));
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    let props = http.props();
    let h = req.headers_mut();
    if let Ok(v) = HeaderValue::from_str(&props.user_agent) {
        h.insert("User-Agent", v);
    }
    h.insert("Origin", HeaderValue::from_static("https://discord.com"));
    h.insert("Cache-Control", HeaderValue::from_static("no-cache"));
    h.insert("Pragma", HeaderValue::from_static("no-cache"));
    if let Ok(v) = HeaderValue::from_str(&format!("{},en;q=0.9", props.locale)) {
        h.insert("Accept-Language", v);
    }
    match timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(req)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(format!("connect failed: {e}")),
        Err(_) => Err("connect timed out".into()),
    }
}

struct Ctx<'a> {
    http: &'a Http,
    store: &'a Arc<RwLock<Store>>,
    events: &'a mpsc::UnboundedSender<Event>,
    session: &'a mut Option<Session>,
    seq: &'a mut Option<u64>,
    failures: &'a mut u32,
}

fn text(v: Value) -> WsMessage {
    WsMessage::text(v.to_string())
}

/// Reads frames until a full payload is available.
async fn next_payload<S>(stream: &mut S, inflater: &mut Inflater) -> Result<Payload, Outcome>
where
    S: futures_util::Stream<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let msg = match stream.next().await {
            Some(Ok(m)) => m,
            Some(Err(e)) => return Err(Outcome::Retry { resume: true, reason: format!("socket error: {e}") }),
            None => return Err(Outcome::Retry { resume: true, reason: "connection closed".into() }),
        };
        let bytes = match msg {
            WsMessage::Binary(b) => match inflater.push(&b) {
                Ok(Some(out)) => out,
                Ok(None) => continue,
                Err(e) => return Err(Outcome::Retry { resume: false, reason: e }),
            },
            WsMessage::Text(t) => t.as_bytes().to_vec(),
            WsMessage::Close(frame) => return Err(close_outcome(frame)),
            _ => continue,
        };
        match serde_json::from_slice::<Payload>(&bytes) {
            Ok(p) => return Ok(p),
            Err(e) => tracing::warn!("unparseable gateway payload: {e}"),
        }
    }
}

fn close_outcome(frame: Option<CloseFrame>) -> Outcome {
    let (code, reason) = match frame {
        Some(f) => (u16::from(f.code), f.reason.to_string()),
        None => (0, String::new()),
    };
    let reason_text = format!("closed by Discord ({code}{}{reason})", if reason.is_empty() { "" } else { ": " });
    match code {
        4004 => Outcome::Fatal("Discord rejected the token (authentication failed). Log in again.".into()),
        4010..=4014 => Outcome::Fatal(reason_text),
        4007 | 4009 => Outcome::Retry { resume: false, reason: reason_text },
        _ => Outcome::Retry { resume: true, reason: reason_text },
    }
}

async fn run_session(ws: Ws, ctx: &mut Ctx<'_>, cmds: &mut mpsc::UnboundedReceiver<Command>) -> Outcome {
    let (mut sink, mut stream) = ws.split();
    let mut inflater = Inflater::new();

    // 1. Hello
    let hello = match timeout(Duration::from_secs(20), next_payload(&mut stream, &mut inflater)).await {
        Ok(Ok(p)) if p.op == 10 => p,
        Ok(Ok(p)) => return Outcome::Retry { resume: true, reason: format!("expected Hello, got op {}", p.op) },
        Ok(Err(o)) => return o,
        Err(_) => return Outcome::Retry { resume: true, reason: "no Hello from gateway".into() },
    };
    let interval_ms = hello
        .d
        .as_ref()
        .and_then(|d| serde_json::from_str::<Value>(d.get()).ok())
        .and_then(|v| v["heartbeat_interval"].as_u64())
        .unwrap_or(41_250);
    let interval = Duration::from_millis(interval_ms);
    let mut next_hb = Instant::now() + interval.mul_f64(jitter_fraction());
    let mut acked = true;

    // 2. Identify or resume
    let token = ctx.http.token();
    let hello_reply = match ctx.session.as_ref() {
        Some(s) => json!({ "op": 6, "d": { "token": token, "session_id": s.id, "seq": *ctx.seq } }),
        None => json!({
            "op": 2,
            "d": {
                "token": token,
                "capabilities": CAPABILITIES,
                "properties": ctx.http.props().identify_properties(),
                "presence": { "status": "unknown", "since": 0, "activities": [], "afk": false },
                "compress": false,
                "client_state": { "guild_versions": {}, "api_code_version": 0 },
            }
        }),
    };
    if let Err(e) = sink.send(text(hello_reply)).await {
        return Outcome::Retry { resume: true, reason: format!("send failed: {e}") };
    }

    // 3. Main loop
    loop {
        tokio::select! {
            p = next_payload(&mut stream, &mut inflater) => {
                let p = match p { Ok(p) => p, Err(o) => return o };
                match p.op {
                    0 => {
                        if let Some(s) = p.s { *ctx.seq = Some(s); }
                        if let Some(o) = dispatch(ctx, p.t.as_deref().unwrap_or(""), p.d.as_deref()) {
                            return o;
                        }
                    }
                    1 => {
                        if let Err(e) = sink.send(text(json!({ "op": 1, "d": *ctx.seq }))).await {
                            return Outcome::Retry { resume: true, reason: format!("send failed: {e}") };
                        }
                    }
                    7 => return Outcome::Retry { resume: true, reason: "Discord asked to reconnect".into() },
                    9 => {
                        let resumable = p.d.as_ref().is_some_and(|d| d.get() == "true");
                        return Outcome::Retry { resume: resumable, reason: "session invalidated".into() };
                    }
                    11 => acked = true,
                    _ => {}
                }
            }
            _ = sleep_until(next_hb) => {
                if !acked {
                    let _ = sink.send(WsMessage::Close(Some(CloseFrame { code: CloseCode::Library(4000), reason: "zombied".into() }))).await;
                    return Outcome::Retry { resume: true, reason: "heartbeat not acknowledged".into() };
                }
                if let Err(e) = sink.send(text(json!({ "op": 1, "d": *ctx.seq }))).await {
                    return Outcome::Retry { resume: true, reason: format!("send failed: {e}") };
                }
                acked = false;
                next_hb = Instant::now() + interval;
            }
            cmd = cmds.recv() => match cmd {
                Some(Command::Send(v)) => {
                    if let Err(e) = sink.send(text(v)).await {
                        return Outcome::Retry { resume: true, reason: format!("send failed: {e}") };
                    }
                }
                None | Some(Command::Shutdown) => {
                    let _ = sink.send(WsMessage::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))).await;
                    return Outcome::Shutdown;
                }
            },
        }
    }
}

/// Handles a dispatch; returns an outcome only if the session must end.
fn dispatch(ctx: &mut Ctx<'_>, t: &str, d: Option<&RawValue>) -> Option<Outcome> {
    let data = d.map_or("null", |d| d.get());
    match t {
        "READY" => {
            let ready: Ready = match serde_json::from_str(data) {
                Ok(r) => r,
                Err(e) => return Some(Outcome::Fatal(format!("could not parse READY: {e}"))),
            };
            *ctx.session = Some(Session {
                id: ready.session_id.clone(),
                resume_url: ready.resume_gateway_url.clone().unwrap_or_else(|| GATEWAY_URL.into()),
            });
            if let Some(tok) = ready.auth_token.clone() {
                tracing::info!("received a refreshed auth token");
                ctx.http.set_token(tok.clone());
                let _ = ctx.events.send(Event::TokenRefreshed(tok));
            }
            tracing::info!(guilds = ready.guilds.len(), dms = ready.private_channels.len(), "READY");
            lock_write(ctx.store).load_ready(ready);
            *ctx.failures = 0;
            let _ = ctx.events.send(Event::Ready);
        }
        "VOICE_SERVER_UPDATE" => match serde_json::from_str::<crate::model::VoiceServer>(data) {
            Ok(vs) => {
                let _ = ctx.events.send(Event::VoiceServer(vs));
            }
            Err(e) => tracing::warn!("failed to parse VOICE_SERVER_UPDATE: {e}"),
        },
        "STREAM_CREATE" | "STREAM_UPDATE" => match serde_json::from_str::<crate::model::GoLiveStream>(data) {
            Ok(s) => {
                let _ = ctx.events.send(Event::Stream(s));
            }
            Err(e) => tracing::warn!("failed to parse {t}: {e}"),
        },
        "STREAM_SERVER_UPDATE" => match serde_json::from_str::<crate::model::StreamServer>(data) {
            Ok(s) => {
                let _ = ctx.events.send(Event::StreamServer(s));
            }
            Err(e) => tracing::warn!("failed to parse STREAM_SERVER_UPDATE: {e}"),
        },
        "STREAM_DELETE" => match serde_json::from_str::<crate::model::StreamDelete>(data) {
            Ok(s) => {
                let _ = ctx.events.send(Event::StreamDelete(s));
            }
            Err(e) => tracing::warn!("failed to parse STREAM_DELETE: {e}"),
        },
        "RESUMED" => {
            *ctx.failures = 0;
            tracing::info!("session resumed");
            let _ = ctx.events.send(Event::Resumed);
        }
        _ => {
            let result = lock_write(ctx.store).apply(t, data);
            match result {
                Ok(Update::None) => {}
                Ok(u) => {
                    let _ = ctx.events.send(Event::Update(u));
                }
                Err(e) => tracing::warn!("failed to apply {t}: {e}"),
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    #[test]
    fn inflates_zlib_stream_across_frames() {
        let p1 = br#"{"op":10,"d":{"heartbeat_interval":41250}}"#.to_vec();
        let big: String = format!(
            r#"{{"op":0,"s":1,"t":"X","d":{{"blob":"{}"}}}}"#,
            (0..200_000).map(|i| char::from(b'a' + (i * 7 % 26) as u8)).collect::<String>()
        );
        let mut z = Compress::new(Compression::default(), true);
        let mut c1 = Vec::new();
        let mut input = &p1[..];
        while !input.is_empty() || c1.is_empty() {
            c1.reserve(4096);
            let before = z.total_in();
            z.compress_vec(input, &mut c1, FlushCompress::Sync).unwrap();
            input = &input[(z.total_in() - before) as usize..];
        }
        let mut c2 = Vec::new();
        let mut input = big.as_bytes();
        loop {
            c2.reserve(64 * 1024);
            let before = z.total_in();
            z.compress_vec(input, &mut c2, FlushCompress::Sync).unwrap();
            input = &input[(z.total_in() - before) as usize..];
            if input.is_empty() && c2.len() < c2.capacity() {
                break;
            }
        }
        assert!(c1.ends_with(&[0, 0, 0xff, 0xff]));
        assert!(c2.ends_with(&[0, 0, 0xff, 0xff]));

        let mut inf = Inflater::new();
        assert_eq!(inf.push(&c1).unwrap().unwrap(), p1);
        // Second payload split over several websocket frames.
        let (a, b) = c2.split_at(c2.len() / 3);
        assert!(inf.push(a).unwrap().is_none());
        assert_eq!(inf.push(b).unwrap().unwrap(), big.as_bytes());
    }

    #[test]
    fn close_codes() {
        let f = |code: u16| Some(CloseFrame { code: CloseCode::from(code), reason: "".into() });
        assert!(matches!(close_outcome(f(4004)), Outcome::Fatal(_)));
        assert!(matches!(close_outcome(f(4014)), Outcome::Fatal(_)));
        assert!(matches!(close_outcome(f(4009)), Outcome::Retry { resume: false, .. }));
        assert!(matches!(close_outcome(f(4000)), Outcome::Retry { resume: true, .. }));
        assert!(matches!(close_outcome(None), Outcome::Retry { resume: true, .. }));
    }
}
