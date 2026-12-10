//! chinwag-core: a Discord user-account client library with no UI code.
//!
//! Start a [`Client`] with an [`Http`] (token + client properties), then read
//! [`Event`]s and the shared [`Store`].

mod gateway;
pub mod http;
pub mod id;
pub mod model;
pub mod props;
pub mod remote_auth;
pub mod store;

pub use http::Http;
pub use id::Id;
pub use props::ClientProperties;
pub use store::{Store, Update};

use gateway::Command;
use model::{LocalState, Message};
use serde_json::json;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tokio::sync::mpsc;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("the token is invalid or expired")]
    Unauthorized,
    #[error("Discord asked for a captcha, which chinwag can't show yet")]
    CaptchaRequired,
    #[error("Discord error {status}: {message}")]
    Api { status: u16, code: Option<u64>, message: String },
    #[error("unexpected response: {0}")]
    Json(#[from] serde_json::Error),
}

/// Things that happen on the connection. Data changes arrive as `Update`.
#[derive(Debug, Clone)]
pub enum Event {
    Connecting,
    /// READY received and the store has been (re)loaded.
    Ready,
    Resumed,
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
    /// The connection stopped for good (e.g. invalid token).
    Fatal(String),
    /// Discord issued a new token; persist it in place of the old one.
    TokenRefreshed(String),
    /// Voice server assigned (or reassigned) after joining a voice channel.
    VoiceServer(model::VoiceServer),
    /// A Go Live stream was created or updated (viewers, paused).
    Stream(model::GoLiveStream),
    StreamServer(model::StreamServer),
    StreamDelete(model::StreamDelete),
    Update(Update),
}

/// Selects rustls's aws-lc-rs backend. Needed because some dependencies
/// (songbird's websocket stack) also enable the `ring` backend, and rustls
/// refuses to guess when both are compiled in.
pub fn ensure_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
}

pub(crate) fn lock_write(s: &RwLock<Store>) -> RwLockWriteGuard<'_, Store> {
    s.write().unwrap_or_else(|e| e.into_inner())
}

/// Messages fetched per history page.
pub const HISTORY_PAGE: u8 = 50;

#[derive(Clone)]
pub struct Client {
    http: Http,
    store: Arc<RwLock<Store>>,
    cmds: mpsc::UnboundedSender<Command>,
}

impl Client {
    /// Starts the gateway connection in the background.
    pub fn start(http: Http) -> (Client, mpsc::UnboundedReceiver<Event>) {
        let (etx, erx) = mpsc::unbounded_channel();
        let (ctx, crx) = mpsc::unbounded_channel();
        let store = Arc::new(RwLock::new(Store::default()));
        tokio::spawn(gateway::run(http.clone(), store.clone(), etx, crx));
        (Client { http, store, cmds: ctx }, erx)
    }

    /// A client with no gateway connection, for tests and offline rendering.
    #[doc(hidden)]
    pub fn offline(http: Http) -> Client {
        let (cmds, _) = mpsc::unbounded_channel();
        Client { http, store: Arc::new(RwLock::new(Store::default())), cmds }
    }

    pub fn http(&self) -> &Http {
        &self.http
    }

    pub fn store(&self) -> RwLockReadGuard<'_, Store> {
        self.store.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn store_mut(&self) -> RwLockWriteGuard<'_, Store> {
        lock_write(&self.store)
    }

    pub fn shutdown(&self) {
        let _ = self.cmds.send(Command::Shutdown);
    }

    /// Subscribes to live events for a guild, as the official client does
    /// when you open it (needed for typing indicators and large guilds).
    pub fn subscribe_guild(&self, guild: Id) {
        let mut subs = serde_json::Map::new();
        subs.insert(
            guild.to_string(),
            json!({ "typing": true, "threads": true, "activities": true, "member_updates": false,
                    "channels": {}, "thread_member_lists": [] }),
        );
        let _ = self.cmds.send(Command::Send(json!({ "op": 37, "d": { "subscriptions": subs } })));
    }

    /// Joins, moves between or (with `channel: None`) leaves voice channels,
    /// and updates the mute/deafen state others see.
    pub fn update_voice_state(&self, guild: Option<Id>, channel: Option<Id>, self_mute: bool, self_deaf: bool) {
        let _ = self.cmds.send(Command::Send(json!({
            "op": 4,
            "d": { "guild_id": guild, "channel_id": channel, "self_mute": self_mute,
                   "self_deaf": self_deaf, "self_video": false }
        })));
    }

    /// The key Discord uses for a guild Go Live stream.
    pub fn stream_key(guild: Id, channel: Id, user: Id) -> String {
        format!("guild:{guild}:{channel}:{user}")
    }

    /// Starts Go Live in the voice channel we're in. Discord answers with
    /// `Event::Stream` and `Event::StreamServer`.
    pub fn create_stream(&self, guild: Id, channel: Id, key: &str) {
        let _ = self.cmds.send(Command::Send(json!({
            "op": 18,
            "d": { "type": "guild", "guild_id": guild, "channel_id": channel, "preferred_region": null }
        })));
        self.set_stream_paused(key, false);
    }

    pub fn set_stream_paused(&self, key: &str, paused: bool) {
        let _ = self.cmds.send(Command::Send(json!({ "op": 22, "d": { "stream_key": key, "paused": paused } })));
    }

    /// Starts watching someone's stream in the voice channel we're in.
    /// Discord answers with `Event::Stream` and `Event::StreamServer` for
    /// that key (or `Event::StreamDelete` if it can't be watched).
    pub fn watch_stream(&self, key: &str) {
        let _ = self.cmds.send(Command::Send(json!({ "op": 20, "d": { "stream_key": key } })));
    }

    /// Stops our stream, or stops watching someone else's.
    pub fn delete_stream(&self, key: &str) {
        let _ = self.cmds.send(Command::Send(json!({ "op": 19, "d": { "stream_key": key } })));
    }

    /// Loads the next page of older messages. Returns how many arrived.
    pub async fn load_history(&self, channel: Id) -> Result<usize, Error> {
        let before = self.store().oldest_message(channel);
        let msgs = self.http.messages(channel, before, HISTORY_PAGE).await?;
        let n = msgs.len();
        self.store_mut().insert_history(channel, msgs, HISTORY_PAGE as usize);
        Ok(n)
    }

    /// Sends a message, showing it immediately as "sending".
    pub async fn send_message(&self, channel: Id, content: String, reply_to: Option<Id>) -> Result<(), Error> {
        let nonce = Id::now();
        let nonce_s = nonce.to_string();
        let guild = {
            let mut st = self.store_mut();
            let guild = st.channels.get(&channel).and_then(|c| c.guild_id);
            let referenced = reply_to
                .and_then(|r| st.messages.get(&channel)?.messages.iter().find(|m| m.id == r).cloned().map(Box::new));
            let pending = Message {
                id: nonce,
                channel_id: channel,
                guild_id: guild,
                author: st.me.clone().unwrap_or_default(),
                content: content.clone(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                nonce: Some(json!(nonce_s)),
                referenced_message: referenced,
                local: LocalState::Sending,
                ..Default::default()
            };
            st.insert_pending(pending);
            guild
        };
        match self.http.send_message(channel, guild, &content, &nonce_s, reply_to).await {
            Ok(m) => {
                self.store_mut().apply_sent(m);
                Ok(())
            }
            Err(e) => {
                self.store_mut().mark_failed(channel, &nonce_s);
                Err(e)
            }
        }
    }

    pub async fn edit_message(&self, channel: Id, message: Id, content: String) -> Result<(), Error> {
        let m = self.http.edit_message(channel, message, &content).await?;
        let mut st = self.store_mut();
        if let Some(slot) =
            st.messages.get_mut(&channel).and_then(|cm| cm.messages.iter_mut().find(|x| x.id == message))
        {
            slot.content = m.content;
            slot.edited_timestamp = m.edited_timestamp;
        }
        Ok(())
    }

    pub async fn delete_message(&self, channel: Id, message: Id) -> Result<(), Error> {
        self.http.delete_message(channel, message).await?;
        if let Some(cm) = self.store_mut().messages.get_mut(&channel) {
            cm.messages.retain(|m| m.id != message);
        }
        Ok(())
    }

    /// Marks a channel as read (locally right away, then on Discord).
    pub async fn ack(&self, channel: Id) -> Result<(), Error> {
        let req = self.store_mut().mark_read(channel);
        match req {
            Some(r) => self.http.ack(r.channel, r.message, r.flags, r.last_viewed).await,
            None => Ok(()),
        }
    }

    pub async fn typing(&self, channel: Id) -> Result<(), Error> {
        self.http.typing(channel).await
    }
}
