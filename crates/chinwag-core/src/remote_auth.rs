//! QR-code login ("remote auth"): the terminal plays the desktop role and a
//! logged-in phone scans the code and confirms.
//!
//! Protocol (Userdoccers, remote auth gateway v2):
//! 1. Connect to the remote auth gateway, receive `hello`.
//! 2. Send our RSA-2048 public key (`init`), decrypt the `nonce_proof`
//!    challenge and send it back.
//! 3. `pending_remote_init` gives the fingerprint shown as a QR code.
//! 4. After scanning, `pending_ticket` carries the (encrypted) user, then
//!    `pending_login` a ticket that REST exchanges for an encrypted token.

use crate::http::Http;
use crate::id::Id;
use crate::props::ClientProperties;
use aws_lc_rs::digest;
use aws_lc_rs::encoding::AsDer;
use aws_lc_rs::rsa::{KeySize, OAEP_SHA256_MGF1SHA256, OaepPrivateDecryptingKey, PrivateDecryptingKey};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;

pub const REMOTE_AUTH_URL: &str = "wss://remote-auth-gateway.discord.gg/?v=2";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteAuthEvent {
    /// Show this URL as a QR code.
    Qr(String),
    /// The code was scanned; waiting for the user to confirm on their phone.
    Scanned(ScannedUser),
    /// The phone confirmed and the token was received.
    Token(String),
    /// The user declined on their phone.
    Cancelled,
    /// The code expired before anyone finished logging in.
    Expired,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedUser {
    pub id: Id,
    pub username: String,
    pub discriminator: String,
    pub avatar: Option<String>,
}

/// A running QR login. Dropping it stops the session.
pub struct RemoteAuth {
    task: JoinHandle<()>,
}

impl Drop for RemoteAuth {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl RemoteAuth {
    pub fn start(props: Arc<ClientProperties>) -> (RemoteAuth, mpsc::UnboundedReceiver<RemoteAuthEvent>) {
        crate::ensure_crypto_provider();
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            if let Err(e) = run(props, &tx).await {
                tracing::warn!("remote auth failed: {e}");
                let _ = tx.send(RemoteAuthEvent::Failed(e));
            }
        });
        (RemoteAuth { task }, rx)
    }
}

struct Keys {
    private: OaepPrivateDecryptingKey,
    spki: Vec<u8>,
}

impl Keys {
    fn generate() -> Result<Self, String> {
        let key = PrivateDecryptingKey::generate(KeySize::Rsa2048).map_err(|_| "could not generate an RSA key")?;
        let spki = key.public_key().as_der().map_err(|_| "could not encode the public key")?.as_ref().to_vec();
        let private = OaepPrivateDecryptingKey::new(key).map_err(|_| "could not create the OAEP key")?;
        Ok(Self { private, spki })
    }

    /// Decrypts a base64 (standard alphabet) RSA-OAEP-SHA256 ciphertext.
    fn decrypt_b64(&self, data: &str) -> Result<Vec<u8>, String> {
        let ct = STANDARD.decode(data).map_err(|e| format!("bad base64 from Discord: {e}"))?;
        let mut out = vec![0u8; self.private.min_output_size()];
        let pt = self
            .private
            .decrypt(&OAEP_SHA256_MGF1SHA256, &ct, &mut out, None)
            .map_err(|_| "could not decrypt data from Discord".to_string())?;
        Ok(pt.to_vec())
    }

    fn fingerprint(&self) -> String {
        URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, &self.spki))
    }
}

/// Parses `id:discriminator:avatar:username` (avatar `0` means none).
pub fn parse_user_payload(s: &str) -> Option<ScannedUser> {
    let mut parts = s.splitn(4, ':');
    let id: Id = parts.next()?.parse().ok()?;
    let discriminator = parts.next()?.to_string();
    let avatar = parts.next().filter(|a| *a != "0" && !a.is_empty()).map(str::to_string);
    let username = parts.next()?.to_string();
    Some(ScannedUser { id, username, discriminator, avatar })
}

async fn run(props: Arc<ClientProperties>, tx: &mpsc::UnboundedSender<RemoteAuthEvent>) -> Result<(), String> {
    let keys = tokio::task::spawn_blocking(Keys::generate).await.map_err(|e| e.to_string())??;

    let mut req = REMOTE_AUTH_URL.into_client_request().map_err(|e| e.to_string())?;
    let h = req.headers_mut();
    h.insert("Origin", HeaderValue::from_static("https://discord.com"));
    if let Ok(v) = HeaderValue::from_str(&props.user_agent) {
        h.insert("User-Agent", v);
    }
    let (ws, _) = timeout(Duration::from_secs(20), tokio_tungstenite::connect_async(req))
        .await
        .map_err(|_| "connecting to Discord timed out".to_string())?
        .map_err(|e| format!("could not connect to Discord: {e}"))?;
    let (mut sink, mut stream) = ws.split();

    let mut heartbeat_every = Duration::from_secs(41);
    let mut next_hb = Instant::now() + heartbeat_every;
    let mut acked = true;

    loop {
        tokio::select! {
            msg = stream.next() => {
                let text = match msg {
                    Some(Ok(WsMessage::Text(t))) => t.to_string(),
                    Some(Ok(WsMessage::Close(frame))) => {
                        let code = frame.map(|f| u16::from(f.code)).unwrap_or(0);
                        return match code {
                            4003 => { let _ = tx.send(RemoteAuthEvent::Expired); Ok(()) }
                            1000 => { let _ = tx.send(RemoteAuthEvent::Cancelled); Ok(()) }
                            c => Err(format!("Discord closed the login session (code {c})")),
                        };
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(e)) => return Err(format!("connection error: {e}")),
                    None => return Err("connection closed".into()),
                };
                let v: Value = serde_json::from_str(&text).map_err(|e| format!("bad message from Discord: {e}"))?;
                match v["op"].as_str().unwrap_or("") {
                    "hello" => {
                        if let Some(ms) = v["heartbeat_interval"].as_u64() {
                            heartbeat_every = Duration::from_millis(ms);
                            next_hb = Instant::now() + heartbeat_every;
                        }
                        let init = json!({ "op": "init", "encoded_public_key": STANDARD.encode(&keys.spki) });
                        sink.send(WsMessage::text(init.to_string())).await.map_err(|e| e.to_string())?;
                    }
                    "nonce_proof" => {
                        let nonce = keys.decrypt_b64(v["encrypted_nonce"].as_str().unwrap_or(""))?;
                        let proof = json!({ "op": "nonce_proof", "nonce": URL_SAFE_NO_PAD.encode(nonce) });
                        sink.send(WsMessage::text(proof.to_string())).await.map_err(|e| e.to_string())?;
                    }
                    "pending_remote_init" => {
                        let fp = v["fingerprint"].as_str().unwrap_or("");
                        if fp != keys.fingerprint() {
                            return Err("the login fingerprint didn't match our key; try again".into());
                        }
                        let _ = tx.send(RemoteAuthEvent::Qr(format!("https://discord.com/ra/{fp}")));
                    }
                    "pending_ticket" => {
                        let raw = keys.decrypt_b64(v["encrypted_user_payload"].as_str().unwrap_or(""))?;
                        let s = String::from_utf8_lossy(&raw);
                        let user = parse_user_payload(&s).ok_or("unexpected user data from Discord")?;
                        let _ = tx.send(RemoteAuthEvent::Scanned(user));
                    }
                    "pending_login" => {
                        let ticket = v["ticket"].as_str().unwrap_or("").to_string();
                        let http = Http::new(String::new(), props.clone()).map_err(|e| e.to_string())?;
                        let encrypted = http.remote_auth_login(&ticket).await.map_err(|e| match e {
                            crate::Error::CaptchaRequired => {
                                "Discord wants a captcha for this login, which chinwag can't show yet. Paste a token instead.".to_string()
                            }
                            other => format!("exchanging the login ticket failed: {other}"),
                        })?;
                        let token = keys.decrypt_b64(&encrypted)?;
                        let token = String::from_utf8(token).map_err(|_| "the token wasn't valid text")?;
                        let _ = tx.send(RemoteAuthEvent::Token(token));
                        let _ = sink.close().await;
                        return Ok(());
                    }
                    "cancel" => {
                        let _ = tx.send(RemoteAuthEvent::Cancelled);
                        return Ok(());
                    }
                    "heartbeat_ack" => acked = true,
                    other => tracing::debug!("remote auth: ignoring op {other}"),
                }
            }
            _ = sleep_until(next_hb) => {
                if !acked {
                    return Err("Discord stopped responding".into());
                }
                sink.send(WsMessage::text(r#"{"op":"heartbeat"}"#)).await.map_err(|e| e.to_string())?;
                acked = false;
                next_hb = Instant::now() + heartbeat_every;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_lc_rs::rsa::{OaepPublicEncryptingKey, PublicEncryptingKey};

    #[test]
    fn user_payload() {
        let u = parse_user_payload("852892297661906993:0:05145cc5646fbcba277b6d5ea2030610:dolfies").unwrap();
        assert_eq!(u.id, Id(852892297661906993));
        assert_eq!(u.username, "dolfies");
        assert_eq!(u.avatar.as_deref(), Some("05145cc5646fbcba277b6d5ea2030610"));
        let u = parse_user_payload("1:0:0:name:with:colons").unwrap();
        assert_eq!(u.avatar, None);
        assert_eq!(u.username, "name:with:colons");
        assert!(parse_user_payload("garbage").is_none());
    }

    #[test]
    fn key_roundtrip_and_fingerprint() {
        let keys = Keys::generate().unwrap();
        // Encrypt with the exported SPKI, as Discord would.
        let public = PublicEncryptingKey::from_der(&keys.spki).unwrap();
        let oaep = OaepPublicEncryptingKey::new(public).unwrap();
        let mut ct = vec![0u8; oaep.ciphertext_size()];
        let ct = oaep.encrypt(&OAEP_SHA256_MGF1SHA256, b"nonce-123", &mut ct, None).unwrap();
        assert_eq!(keys.decrypt_b64(&STANDARD.encode(ct)).unwrap(), b"nonce-123");
        let fp = keys.fingerprint();
        assert_eq!(fp.len(), 43);
        assert!(!fp.contains('=') && !fp.contains('+') && !fp.contains('/'));
    }
}
