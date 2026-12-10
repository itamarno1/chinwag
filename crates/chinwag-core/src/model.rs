//! Data types received from Discord. Parsing is deliberately lenient: unknown
//! fields are ignored and most fields are optional, because user-account
//! payloads change often and are not officially documented.

use crate::id::{Id, u64_str};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Channel type constants.
pub mod channel_type {
    pub const GUILD_TEXT: u8 = 0;
    pub const DM: u8 = 1;
    pub const GUILD_VOICE: u8 = 2;
    pub const GROUP_DM: u8 = 3;
    pub const GUILD_CATEGORY: u8 = 4;
    pub const GUILD_NEWS: u8 = 5;
    pub const NEWS_THREAD: u8 = 10;
    pub const PUBLIC_THREAD: u8 = 11;
    pub const PRIVATE_THREAD: u8 = 12;
    pub const GUILD_STAGE_VOICE: u8 = 13;
    pub const GUILD_DIRECTORY: u8 = 14;
    pub const GUILD_FORUM: u8 = 15;
    pub const GUILD_MEDIA: u8 = 16;
}

/// Permission bits used by the client.
pub mod permission {
    pub const ADMINISTRATOR: u64 = 1 << 3;
    pub const VIEW_CHANNEL: u64 = 1 << 10;
    pub const SEND_MESSAGES: u64 = 1 << 11;
    pub const MANAGE_MESSAGES: u64 = 1 << 13;
    pub const READ_MESSAGE_HISTORY: u64 = 1 << 16;
    pub const CONNECT: u64 = 1 << 20;
    pub const ALL: u64 = u64::MAX;
}

/// Deserializes a Vec, dropping (and logging) elements that fail to parse,
/// so one odd object can't break a whole payload.
pub(crate) fn lenient_vec<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw: Option<Vec<Value>> = Option::deserialize(d)?;
    Ok(raw
        .unwrap_or_default()
        .into_iter()
        .filter_map(|v| match serde_json::from_value(v) {
            Ok(t) => Some(t),
            Err(e) => {
                tracing::warn!("skipping unparseable {}: {e}", std::any::type_name::<T>());
                None
            }
        })
        .collect())
}

/// Like `Option<T>` but turns parse failures into `None` instead of an error.
pub(crate) fn lenient_opt<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let raw: Option<Value> = Option::deserialize(d)?;
    Ok(raw.and_then(|v| match serde_json::from_value(v) {
        Ok(t) => Some(t),
        Err(e) => {
            tracing::warn!("ignoring unparseable {}: {e}", std::any::type_name::<T>());
            None
        }
    }))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct User {
    pub id: Id,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub global_name: Option<String>,
    #[serde(default)]
    pub discriminator: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
    #[serde(default)]
    pub bot: bool,
}

impl User {
    /// The name Discord shows: display name if set, otherwise username.
    pub fn display_name(&self) -> &str {
        match &self.global_name {
            Some(n) if !n.is_empty() => n,
            _ => &self.username,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Role {
    pub id: Id,
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "u64_str")]
    pub permissions: u64,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub color: u32,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Overwrite {
    pub id: Id,
    /// 0 = role, 1 = member. Older payloads use the strings "role"/"member".
    #[serde(rename = "type", deserialize_with = "overwrite_kind")]
    pub kind: u8,
    #[serde(default, deserialize_with = "u64_str")]
    pub allow: u64,
    #[serde(default, deserialize_with = "u64_str")]
    pub deny: u64,
}

fn overwrite_kind<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Number(n) => n.as_u64().unwrap_or(0) as u8,
        Value::String(s) if s == "member" || s == "1" => 1,
        _ => 0,
    })
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Channel {
    pub id: Id,
    #[serde(rename = "type", default)]
    pub kind: u8,
    #[serde(default)]
    pub guild_id: Option<Id>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub position: i64,
    #[serde(default)]
    pub parent_id: Option<Id>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub last_message_id: Option<Id>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub permission_overwrites: Vec<Overwrite>,
    /// Present on DMs when the payload is deduplicated (READY).
    #[serde(default)]
    pub recipient_ids: Vec<Id>,
    /// Present on DMs in non-deduplicated payloads.
    #[serde(default, deserialize_with = "lenient_vec")]
    pub recipients: Vec<User>,
    #[serde(default)]
    pub owner_id: Option<Id>,
    #[serde(default)]
    pub nsfw: bool,
}

impl Channel {
    pub fn is_private(&self) -> bool {
        matches!(self.kind, channel_type::DM | channel_type::GROUP_DM)
    }
    pub fn is_thread(&self) -> bool {
        matches!(self.kind, channel_type::NEWS_THREAD | channel_type::PUBLIC_THREAD | channel_type::PRIVATE_THREAD)
    }
    pub fn is_voice(&self) -> bool {
        matches!(self.kind, channel_type::GUILD_VOICE | channel_type::GUILD_STAGE_VOICE)
    }
    /// Channels whose message list can be opened in the client.
    pub fn is_text_like(&self) -> bool {
        matches!(
            self.kind,
            channel_type::GUILD_TEXT
                | channel_type::GUILD_NEWS
                | channel_type::DM
                | channel_type::GROUP_DM
                | channel_type::NEWS_THREAD
                | channel_type::PUBLIC_THREAD
                | channel_type::PRIVATE_THREAD
        ) || self.is_voice() // voice channels have a text chat too
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Member {
    #[serde(default, deserialize_with = "lenient_opt")]
    pub user: Option<User>,
    #[serde(default)]
    pub user_id: Option<Id>,
    #[serde(default)]
    pub nick: Option<String>,
    #[serde(default)]
    pub roles: Vec<Id>,
}

impl Member {
    pub fn id(&self) -> Option<Id> {
        self.user_id.or_else(|| self.user.as_ref().map(|u| u.id))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Attachment {
    #[serde(default)]
    pub id: Id,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub content_type: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EmbedAuthor {
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct EmbedField {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub value: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Embed {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub author: Option<EmbedAuthor>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub fields: Vec<EmbedField>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageReference {
    #[serde(default)]
    pub message_id: Option<Id>,
    #[serde(default)]
    pub channel_id: Option<Id>,
    #[serde(default)]
    pub guild_id: Option<Id>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StickerItem {
    #[serde(default)]
    pub name: String,
}

/// Local delivery state for messages sent from this client.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LocalState {
    #[default]
    Delivered,
    Sending,
    Failed,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Message {
    pub id: Id,
    pub channel_id: Id,
    #[serde(default)]
    pub guild_id: Option<Id>,
    #[serde(default)]
    pub author: User,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub member: Option<Member>,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub timestamp: String,
    #[serde(default)]
    pub edited_timestamp: Option<String>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub attachments: Vec<Attachment>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub embeds: Vec<Embed>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub mentions: Vec<User>,
    #[serde(default)]
    pub mention_roles: Vec<Id>,
    #[serde(default)]
    pub mention_everyone: bool,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub message_reference: Option<MessageReference>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub referenced_message: Option<Box<Message>>,
    #[serde(rename = "type", default)]
    pub kind: u8,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub sticker_items: Vec<StickerItem>,
    #[serde(default)]
    pub nonce: Option<Value>,
    #[serde(default)]
    pub flags: u64,
    #[serde(skip)]
    pub local: LocalState,
}

impl Message {
    pub fn nonce_str(&self) -> Option<String> {
        match self.nonce.as_ref()? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
}

/// MESSAGE_UPDATE payloads may be partial; only present fields are applied.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct MessageUpdate {
    pub id: Id,
    pub channel_id: Id,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub edited_timestamp: Option<String>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub embeds: Option<Vec<Embed>>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub attachments: Option<Vec<Attachment>>,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub mentions: Option<Vec<User>>,
}

/// A user's presence in a voice channel.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VoiceState {
    #[serde(default)]
    pub guild_id: Option<Id>,
    #[serde(default)]
    pub channel_id: Option<Id>,
    pub user_id: Id,
    #[serde(default, deserialize_with = "lenient_opt")]
    pub member: Option<Member>,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub deaf: bool,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub self_deaf: bool,
    #[serde(default)]
    pub self_mute: bool,
    #[serde(default)]
    pub self_video: bool,
    #[serde(default)]
    pub self_stream: bool,
    #[serde(default)]
    pub suppress: bool,
}

/// Where to connect for voice; sent after joining a voice channel.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VoiceServer {
    pub token: String,
    #[serde(default)]
    pub guild_id: Option<Id>,
    #[serde(default)]
    pub channel_id: Option<Id>,
    /// `None` while Discord moves the call to another server.
    #[serde(default)]
    pub endpoint: Option<String>,
}

/// A Go Live stream (STREAM_CREATE / STREAM_UPDATE).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GoLiveStream {
    pub stream_key: String,
    /// Only in STREAM_CREATE; identifies the stream's RTC server.
    #[serde(default)]
    pub rtc_server_id: Option<Id>,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub viewer_ids: Vec<Id>,
    #[serde(default)]
    pub paused: bool,
}

/// Where to connect for a stream (STREAM_SERVER_UPDATE).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StreamServer {
    pub stream_key: String,
    #[serde(default)]
    pub endpoint: Option<String>,
    pub token: String,
}

/// A stream ended or couldn't start (STREAM_DELETE).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StreamDelete {
    pub stream_key: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub unavailable: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GuildProperties {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub owner_id: Option<Id>,
    #[serde(default)]
    pub icon: Option<String>,
}

/// A guild as received over the gateway (READY / GUILD_CREATE).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct GatewayGuild {
    pub id: Id,
    #[serde(default)]
    pub unavailable: bool,
    /// With the CLIENT_STATE_V2 capability, name/owner live here.
    #[serde(default, deserialize_with = "lenient_opt")]
    pub properties: Option<GuildProperties>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub owner_id: Option<Id>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub channels: Vec<Channel>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub roles: Vec<Role>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub members: Vec<Member>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub voice_states: Vec<VoiceState>,
    #[serde(default)]
    pub member_count: u64,
}

impl GatewayGuild {
    pub fn name(&self) -> String {
        self.properties
            .as_ref()
            .and_then(|p| p.name.clone())
            .or_else(|| self.name.clone())
            .unwrap_or_else(|| format!("guild {}", self.id))
    }
    pub fn owner(&self) -> Option<Id> {
        self.properties.as_ref().and_then(|p| p.owner_id).or(self.owner_id)
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReadState {
    pub id: Id,
    #[serde(default)]
    pub read_state_type: u8,
    #[serde(default)]
    pub last_message_id: Option<Id>,
    #[serde(default)]
    pub mention_count: u32,
    #[serde(default)]
    pub flags: Option<u64>,
    #[serde(default)]
    pub last_viewed: Option<u64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ChannelOverride {
    pub channel_id: Id,
    #[serde(default)]
    pub muted: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UserGuildSettings {
    /// `None` for the DM settings entry.
    #[serde(default)]
    pub guild_id: Option<Id>,
    #[serde(default)]
    pub muted: bool,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub channel_overrides: Vec<ChannelOverride>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Relationship {
    pub id: Id,
    #[serde(rename = "type", default)]
    pub kind: u8,
    #[serde(default)]
    pub nickname: Option<String>,
}

/// A list that may arrive either as a plain array or as `{ entries: [...] }`
/// (the versioned form enabled by gateway capabilities).
#[derive(Debug, Clone)]
pub struct Versioned<T>(pub Vec<T>);

impl<T> Default for Versioned<T> {
    fn default() -> Self {
        Versioned(Vec::new())
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Versioned<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = Value::deserialize(d)?;
        let arr = match v {
            Value::Array(a) => a,
            Value::Object(mut o) => match o.remove("entries") {
                Some(Value::Array(a)) => a,
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        Ok(Versioned(arr.into_iter().filter_map(|e| serde_json::from_value(e).ok()).collect()))
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct Ready {
    pub user: User,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub users: Vec<User>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub guilds: Vec<GatewayGuild>,
    #[serde(default)]
    pub merged_members: Vec<Vec<Value>>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub private_channels: Vec<Channel>,
    #[serde(default)]
    pub read_state: Versioned<ReadState>,
    #[serde(default)]
    pub user_guild_settings: Versioned<UserGuildSettings>,
    #[serde(default, deserialize_with = "lenient_vec")]
    pub relationships: Vec<Relationship>,
    pub session_id: String,
    #[serde(default)]
    pub resume_gateway_url: Option<String>,
    #[serde(default)]
    pub auth_token: Option<String>,
}
