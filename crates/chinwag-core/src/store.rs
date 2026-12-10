//! In-memory cache of everything the client knows, updated from gateway
//! events and REST responses. UIs read it under a lock and redraw.

use crate::id::Id;
use crate::model::*;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Messages kept per channel; older ones are dropped and re-fetched on scroll.
pub const MAX_CACHED_MESSAGES: usize = 1000;
const TYPING_DURATION: Duration = Duration::from_secs(10);

/// What a gateway event changed, so a UI can react (e.g. ack the open channel).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Update {
    Guilds,
    Channels(Option<Id>),
    Messages(Id),
    Typing(Id),
    ReadState(Id),
    /// Someone joined, left or changed state in a guild's voice channels.
    Voice(Id),
    User,
    None,
}

#[derive(Debug, Clone, Default)]
pub struct Guild {
    pub id: Id,
    pub name: String,
    pub owner_id: Option<Id>,
    pub roles: HashMap<Id, Role>,
    /// Channel IDs in display order (categories followed by their children).
    pub channels: Vec<Id>,
    pub my_roles: Vec<Id>,
    pub member_count: u64,
    pub unavailable: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ChannelMessages {
    /// Oldest first.
    pub messages: Vec<Message>,
    /// True once history has been loaded back to the first message.
    pub reached_start: bool,
}

#[derive(Debug, Clone)]
pub struct Typer {
    pub user_id: Id,
    pub name: String,
    pub until: Instant,
}

/// A message worth a desktop notification (a DM or a mention).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub channel: Id,
    pub guild: Option<Id>,
    pub title: String,
    pub body: String,
}

/// Notifications older than this (e.g. replayed after a resume) are skipped.
const NOTIFY_MAX_AGE_MS: u64 = 2 * 60 * 1000;
const MAX_PENDING_NOTIFICATIONS: usize = 50;

/// Parameters for an ack request, see `Store::mark_read`.
#[derive(Debug, Clone, Copy)]
pub struct AckRequest {
    pub channel: Id,
    pub message: Id,
    pub flags: Option<u64>,
    pub last_viewed: Option<u64>,
}

#[derive(Debug, Default)]
pub struct Store {
    pub me: Option<User>,
    /// This connection's gateway session; voice states with it are ours.
    pub session_id: Option<String>,
    /// Voice states per guild, keyed by user.
    pub voice_states: HashMap<Id, HashMap<Id, VoiceState>>,
    pub users: HashMap<Id, User>,
    pub guilds: Vec<Guild>,
    pub channels: HashMap<Id, Channel>,
    /// DM and group DM IDs, most recently active first.
    pub private_channels: Vec<Id>,
    pub read_states: HashMap<Id, ReadState>,
    /// Keyed by guild ID (`None` = DM settings).
    pub guild_settings: HashMap<Option<Id>, UserGuildSettings>,
    pub blocked: HashSet<Id>,
    pub messages: HashMap<Id, ChannelMessages>,
    pub typing: HashMap<Id, Vec<Typer>>,
    /// Waiting to be shown by the UI; see `take_notifications`.
    pub notifications: Vec<Notification>,
}

// Small payload shapes for events that don't map to a model type.
#[derive(Deserialize)]
struct IdChannel {
    id: Id,
    channel_id: Id,
}
#[derive(Deserialize)]
struct BulkDelete {
    ids: Vec<Id>,
    channel_id: Id,
}
#[derive(Deserialize)]
struct MessageAck {
    channel_id: Id,
    message_id: Id,
    #[serde(default)]
    ack_type: Option<u8>,
    #[serde(default)]
    mention_count: Option<u32>,
    #[serde(default)]
    flags: Option<u64>,
    #[serde(default)]
    last_viewed: Option<u64>,
}
#[derive(Deserialize)]
struct TypingStart {
    channel_id: Id,
    user_id: Id,
    #[serde(default, deserialize_with = "lenient_opt")]
    member: Option<Member>,
}
#[derive(Deserialize)]
struct GuildDelete {
    id: Id,
    #[serde(default)]
    unavailable: bool,
}
#[derive(Deserialize)]
struct RoleEvent {
    guild_id: Id,
    role: Role,
}
#[derive(Deserialize)]
struct RoleDelete {
    guild_id: Id,
    role_id: Id,
}
#[derive(Deserialize)]
struct MemberUpdate {
    guild_id: Id,
    user: User,
    #[serde(default)]
    roles: Vec<Id>,
}
#[derive(Deserialize)]
struct ChannelUnread {
    id: Id,
    #[serde(default)]
    last_message_id: Option<Id>,
}
#[derive(Deserialize)]
struct PassiveUpdate {
    guild_id: Id,
    #[serde(default, alias = "channels", alias = "channel_unread_updates", deserialize_with = "lenient_vec")]
    updated_channels: Vec<ChannelUnread>,
    #[serde(default, alias = "voice_states", deserialize_with = "lenient_vec")]
    updated_voice_states: Vec<VoiceState>,
    #[serde(default)]
    removed_voice_states: Vec<Id>,
    #[serde(default, deserialize_with = "lenient_vec")]
    updated_members: Vec<Member>,
}
#[derive(Deserialize)]
struct SupplementalGuild {
    id: Id,
    #[serde(default, deserialize_with = "lenient_vec")]
    voice_states: Vec<VoiceState>,
}
#[derive(Deserialize)]
struct ReadySupplemental {
    #[serde(default, deserialize_with = "lenient_vec")]
    guilds: Vec<SupplementalGuild>,
}
#[derive(Deserialize)]
struct RelationshipEvent {
    id: Id,
    #[serde(rename = "type", default)]
    kind: u8,
    #[serde(default, deserialize_with = "lenient_opt")]
    user: Option<User>,
}

fn days_since_discord_epoch() -> u64 {
    let now_ms =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
    now_ms.saturating_sub(crate::id::DISCORD_EPOCH_MS) / 86_400_000
}

impl Store {
    pub fn my_id(&self) -> Option<Id> {
        self.me.as_ref().map(|u| u.id)
    }

    pub fn guild(&self, id: Id) -> Option<&Guild> {
        self.guilds.iter().find(|g| g.id == id)
    }

    fn guild_mut(&mut self, id: Id) -> Option<&mut Guild> {
        self.guilds.iter_mut().find(|g| g.id == id)
    }

    fn remember_user(&mut self, u: &User) {
        if u.id.0 != 0 && !u.username.is_empty() {
            self.users.insert(u.id, u.clone());
        }
    }

    // ---------------------------------------------------------------- READY

    pub fn load_ready(&mut self, ready: Ready) {
        // A fresh session may have missed events, so drop all cached state
        // (including messages; the UI re-fetches the open channel).
        *self = Store::default();

        let me = ready.user.id;
        self.session_id = Some(ready.session_id.clone());
        self.remember_user(&ready.user);
        self.me = Some(ready.user);
        for u in &ready.users {
            self.remember_user(u);
        }

        for (i, g) in ready.guilds.into_iter().enumerate() {
            let mut my_roles = my_roles_from(&g.members, me);
            if my_roles.is_none()
                && let Some(list) = ready.merged_members.get(i)
            {
                let members: Vec<Member> = list.iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect();
                my_roles = my_roles_from(&members, me);
            }
            self.add_guild(g, my_roles);
        }

        for c in ready.private_channels {
            self.upsert_channel(c);
        }
        self.sort_private_channels();

        for rs in ready.read_state.0 {
            if rs.read_state_type == 0 {
                self.read_states.insert(rs.id, rs);
            }
        }
        for s in ready.user_guild_settings.0 {
            self.guild_settings.insert(s.guild_id, s);
        }
        self.blocked = ready.relationships.iter().filter(|r| r.kind == 2).map(|r| r.id).collect();
    }

    fn add_guild(&mut self, mut g: GatewayGuild, my_roles: Option<Vec<Id>>) {
        for vs in std::mem::take(&mut g.voice_states) {
            self.set_voice_state(g.id, vs);
        }
        let name = g.name();
        let owner_id = g.owner();
        let existing_roles = self.guild(g.id).map(|x| x.my_roles.clone());
        let mut guild = Guild {
            id: g.id,
            name,
            owner_id,
            roles: g.roles.into_iter().map(|r| (r.id, r)).collect(),
            channels: Vec::new(),
            my_roles: my_roles.or(existing_roles).unwrap_or_default(),
            member_count: g.member_count,
            unavailable: g.unavailable,
        };
        for mut c in g.channels {
            c.guild_id = Some(g.id);
            guild.channels.push(c.id);
            self.channels.insert(c.id, c);
        }
        sort_guild_channels(&mut guild.channels, &self.channels);
        match self.guilds.iter_mut().find(|x| x.id == guild.id) {
            Some(slot) => *slot = guild,
            None => self.guilds.push(guild),
        }
    }

    fn upsert_channel(&mut self, mut c: Channel) {
        for u in &c.recipients {
            self.remember_user(u);
        }
        if c.recipient_ids.is_empty() {
            c.recipient_ids = c.recipients.iter().map(|u| u.id).collect();
        }
        if let Some(old) = self.channels.get(&c.id) {
            c.last_message_id = c.last_message_id.max(old.last_message_id);
        }
        let id = c.id;
        if c.is_private() {
            if !self.private_channels.contains(&id) {
                self.private_channels.insert(0, id);
            }
            self.channels.insert(id, c);
        } else if let Some(gid) = c.guild_id {
            self.channels.insert(id, c);
            let channels = &self.channels;
            if let Some(g) = self.guilds.iter_mut().find(|g| g.id == gid) {
                if !g.channels.contains(&id) {
                    g.channels.push(id);
                }
                sort_guild_channels(&mut g.channels, channels);
            }
        } else {
            self.channels.insert(id, c);
        }
    }

    fn sort_private_channels(&mut self) {
        let channels = &self.channels;
        self.private_channels
            .sort_by_key(|id| std::cmp::Reverse(channels.get(id).and_then(|c| c.last_message_id).unwrap_or(*id)));
    }

    fn remove_channel(&mut self, id: Id) {
        if let Some(c) = self.channels.remove(&id)
            && let Some(gid) = c.guild_id
            && let Some(g) = self.guild_mut(gid)
        {
            g.channels.retain(|x| *x != id);
        }
        self.private_channels.retain(|x| *x != id);
        self.messages.remove(&id);
    }

    // ---------------------------------------------------------- dispatches

    /// Applies a gateway dispatch event. Unknown events are ignored.
    pub fn apply(&mut self, event: &str, data: &str) -> Result<Update, serde_json::Error> {
        Ok(match event {
            "MESSAGE_CREATE" => {
                let m: Message = serde_json::from_str(data)?;
                self.on_message_create(m)
            }
            "MESSAGE_UPDATE" => {
                let u: MessageUpdate = serde_json::from_str(data)?;
                self.on_message_update(u)
            }
            "MESSAGE_DELETE" => {
                let d: IdChannel = serde_json::from_str(data)?;
                if let Some(cm) = self.messages.get_mut(&d.channel_id) {
                    cm.messages.retain(|m| m.id != d.id);
                }
                Update::Messages(d.channel_id)
            }
            "MESSAGE_DELETE_BULK" => {
                let d: BulkDelete = serde_json::from_str(data)?;
                if let Some(cm) = self.messages.get_mut(&d.channel_id) {
                    let ids: HashSet<Id> = d.ids.into_iter().collect();
                    cm.messages.retain(|m| !ids.contains(&m.id));
                }
                Update::Messages(d.channel_id)
            }
            "MESSAGE_ACK" => {
                let a: MessageAck = serde_json::from_str(data)?;
                if a.ack_type.unwrap_or(0) != 0 {
                    return Ok(Update::None);
                }
                let last = self.channels.get(&a.channel_id).and_then(|c| c.last_message_id);
                let rs = self.read_state_entry(a.channel_id);
                rs.last_message_id = Some(a.message_id);
                match a.mention_count {
                    Some(n) => rs.mention_count = n,
                    None if last.is_none_or(|l| a.message_id >= l) => rs.mention_count = 0,
                    None => {}
                }
                if a.flags.is_some() {
                    rs.flags = a.flags;
                }
                if a.last_viewed.is_some() {
                    rs.last_viewed = a.last_viewed;
                }
                Update::ReadState(a.channel_id)
            }
            "TYPING_START" => {
                let t: TypingStart = serde_json::from_str(data)?;
                if Some(t.user_id) == self.my_id() {
                    return Ok(Update::None);
                }
                if let Some(u) = t.member.as_ref().and_then(|m| m.user.as_ref()) {
                    self.remember_user(u);
                }
                let name = t
                    .member
                    .as_ref()
                    .and_then(|m| m.nick.clone())
                    .or_else(|| self.users.get(&t.user_id).map(|u| u.display_name().to_string()))
                    .unwrap_or_else(|| "Someone".into());
                let list = self.typing.entry(t.channel_id).or_default();
                list.retain(|x| x.user_id != t.user_id);
                list.push(Typer { user_id: t.user_id, name, until: Instant::now() + TYPING_DURATION });
                Update::Typing(t.channel_id)
            }
            "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                let c: Channel = serde_json::from_str(data)?;
                let gid = c.guild_id;
                let private = c.is_private();
                self.upsert_channel(c);
                if private {
                    self.sort_private_channels();
                }
                Update::Channels(gid)
            }
            "CHANNEL_DELETE" => {
                let c: Channel = serde_json::from_str(data)?;
                self.remove_channel(c.id);
                Update::Channels(c.guild_id)
            }
            "GUILD_CREATE" => {
                let g: GatewayGuild = serde_json::from_str(data)?;
                let roles = self.my_id().and_then(|me| my_roles_from(&g.members, me));
                self.add_guild(g, roles);
                Update::Guilds
            }
            "GUILD_UPDATE" => {
                let g: GatewayGuild = serde_json::from_str(data)?;
                let name = g.name();
                let owner = g.owner();
                if let Some(slot) = self.guild_mut(g.id) {
                    slot.name = name;
                    slot.owner_id = owner.or(slot.owner_id);
                    if !g.roles.is_empty() {
                        slot.roles = g.roles.into_iter().map(|r| (r.id, r)).collect();
                    }
                }
                Update::Guilds
            }
            "GUILD_DELETE" => {
                let d: GuildDelete = serde_json::from_str(data)?;
                if d.unavailable {
                    if let Some(g) = self.guild_mut(d.id) {
                        g.unavailable = true;
                    }
                } else if let Some(pos) = self.guilds.iter().position(|g| g.id == d.id) {
                    let g = self.guilds.remove(pos);
                    for c in g.channels {
                        self.channels.remove(&c);
                        self.messages.remove(&c);
                    }
                }
                Update::Guilds
            }
            "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                let r: RoleEvent = serde_json::from_str(data)?;
                if let Some(g) = self.guild_mut(r.guild_id) {
                    g.roles.insert(r.role.id, r.role);
                }
                Update::Channels(Some(r.guild_id))
            }
            "GUILD_ROLE_DELETE" => {
                let r: RoleDelete = serde_json::from_str(data)?;
                if let Some(g) = self.guild_mut(r.guild_id) {
                    g.roles.remove(&r.role_id);
                    g.my_roles.retain(|x| *x != r.role_id);
                }
                Update::Channels(Some(r.guild_id))
            }
            "GUILD_MEMBER_UPDATE" => {
                let m: MemberUpdate = serde_json::from_str(data)?;
                if Some(m.user.id) != self.my_id() {
                    return Ok(Update::None);
                }
                if let Some(g) = self.guild_mut(m.guild_id) {
                    g.my_roles = m.roles;
                }
                Update::Channels(Some(m.guild_id))
            }
            "PASSIVE_UPDATE_V1" | "PASSIVE_UPDATE_V2" | "CHANNEL_UNREAD_UPDATE" => {
                let p: PassiveUpdate = serde_json::from_str(data)?;
                for u in p.updated_channels {
                    if let Some(c) = self.channels.get_mut(&u.id) {
                        c.last_message_id = c.last_message_id.max(u.last_message_id);
                    }
                }
                for m in &p.updated_members {
                    if let Some(u) = &m.user {
                        self.remember_user(u);
                    }
                }
                for mut vs in p.updated_voice_states {
                    if vs.member.is_none() {
                        vs.member = p.updated_members.iter().find(|m| m.id() == Some(vs.user_id)).cloned();
                    }
                    self.set_voice_state(p.guild_id, vs);
                }
                if let Some(states) = self.voice_states.get_mut(&p.guild_id) {
                    for u in &p.removed_voice_states {
                        states.remove(u);
                    }
                }
                Update::Channels(Some(p.guild_id))
            }
            "READY_SUPPLEMENTAL" => {
                let r: ReadySupplemental = serde_json::from_str(data)?;
                for g in r.guilds {
                    for vs in g.voice_states {
                        self.set_voice_state(g.id, vs);
                    }
                }
                Update::Guilds
            }
            "VOICE_STATE_UPDATE" => {
                let vs: VoiceState = serde_json::from_str(data)?;
                // Private calls aren't supported yet; they have no guild.
                let Some(gid) = vs.guild_id else { return Ok(Update::None) };
                self.set_voice_state(gid, vs);
                Update::Voice(gid)
            }
            "USER_UPDATE" => {
                let u: User = serde_json::from_str(data)?;
                if Some(u.id) == self.my_id() {
                    self.remember_user(&u);
                    self.me = Some(u);
                }
                Update::User
            }
            "USER_GUILD_SETTINGS_UPDATE" => {
                let s: UserGuildSettings = serde_json::from_str(data)?;
                let gid = s.guild_id;
                self.guild_settings.insert(gid, s);
                Update::Channels(gid)
            }
            "RELATIONSHIP_ADD" => {
                let r: RelationshipEvent = serde_json::from_str(data)?;
                if let Some(u) = &r.user {
                    self.remember_user(u);
                }
                if r.kind == 2 {
                    self.blocked.insert(r.id);
                } else {
                    self.blocked.remove(&r.id);
                }
                Update::User
            }
            "RELATIONSHIP_REMOVE" => {
                let r: RelationshipEvent = serde_json::from_str(data)?;
                self.blocked.remove(&r.id);
                Update::User
            }
            _ => Update::None,
        })
    }

    fn read_state_entry(&mut self, channel: Id) -> &mut ReadState {
        self.read_states.entry(channel).or_insert_with(|| ReadState { id: channel, ..Default::default() })
    }

    fn mentions_me(&self, m: &Message) -> bool {
        let Some(me) = self.my_id() else { return false };
        if m.mentions.iter().any(|u| u.id == me) {
            return true;
        }
        let suppress = m.guild_id.and_then(|g| self.guild_settings.get(&Some(g))).is_some_and(|s| s.muted);
        if suppress {
            return false;
        }
        if m.mention_everyone {
            return true;
        }
        match m.guild_id.and_then(|g| self.guild(g)) {
            Some(g) => m.mention_roles.iter().any(|r| g.my_roles.contains(r)),
            None => false,
        }
    }

    fn on_message_create(&mut self, mut m: Message) -> Update {
        self.remember_user(&m.author);
        for u in &m.mentions {
            self.remember_user(u);
        }
        let ch = m.channel_id;
        let private = self.channels.get(&ch).is_some_and(|c| c.is_private());
        if let Some(c) = self.channels.get_mut(&ch) {
            if m.guild_id.is_none() {
                m.guild_id = c.guild_id;
            }
            c.last_message_id = c.last_message_id.max(Some(m.id));
        }
        if private {
            self.private_channels.retain(|x| *x != ch);
            self.private_channels.insert(0, ch);
        }

        // Read state bookkeeping that Discord expects clients to do locally.
        let me = self.my_id();
        if Some(m.author.id) == me {
            let rs = self.read_state_entry(ch);
            rs.last_message_id = Some(m.id);
            rs.mention_count = 0;
        } else if !self.blocked.contains(&m.author.id) {
            let dm_muted = private && self.is_channel_muted(ch);
            let counts = (private && !dm_muted) || self.mentions_me(&m);
            if counts {
                self.queue_notification(&m);
                let rs = self.read_state_entry(ch);
                if rs.last_message_id.is_none() {
                    rs.last_message_id = Some(Id(m.id.0.saturating_sub(1)));
                }
                rs.mention_count += 1;
            }
        }

        if let Some(list) = self.typing.get_mut(&ch) {
            list.retain(|t| t.user_id != m.author.id);
        }

        if let Some(cm) = self.messages.get_mut(&ch) {
            insert_message(cm, m);
        }
        Update::Messages(ch)
    }

    fn on_message_update(&mut self, u: MessageUpdate) -> Update {
        if let Some(users) = &u.mentions {
            for x in users {
                self.remember_user(x);
            }
        }
        if let Some(m) =
            self.messages.get_mut(&u.channel_id).and_then(|cm| cm.messages.iter_mut().find(|m| m.id == u.id))
        {
            if let Some(c) = u.content {
                m.content = c;
            }
            if u.edited_timestamp.is_some() {
                m.edited_timestamp = u.edited_timestamp;
            }
            if let Some(e) = u.embeds {
                m.embeds = e;
            }
            if let Some(a) = u.attachments {
                m.attachments = a;
            }
            if let Some(x) = u.mentions {
                m.mentions = x;
            }
        }
        Update::Messages(u.channel_id)
    }

    // ------------------------------------------------------------ messages

    /// Merges fetched history. `requested` is the page size that was asked for.
    pub fn insert_history(&mut self, channel: Id, msgs: Vec<Message>, requested: usize) {
        for m in &msgs {
            self.remember_user(&m.author);
        }
        let short = msgs.len() < requested;
        let cm = self.messages.entry(channel).or_default();
        for m in msgs {
            insert_message(cm, m);
        }
        if short {
            cm.reached_start = true;
        }
    }

    /// Adds a locally-sent message shown until the server echoes it back.
    pub fn insert_pending(&mut self, msg: Message) {
        let cm = self.messages.entry(msg.channel_id).or_default();
        insert_message(cm, msg);
    }

    pub fn mark_failed(&mut self, channel: Id, nonce: &str) {
        if let Some(m) = self.messages.get_mut(&channel).and_then(|cm| {
            cm.messages.iter_mut().find(|m| m.local == LocalState::Sending && m.nonce_str().as_deref() == Some(nonce))
        }) {
            m.local = LocalState::Failed;
        }
    }

    pub fn apply_sent(&mut self, msg: Message) {
        self.on_message_create(msg);
    }

    pub fn oldest_message(&self, channel: Id) -> Option<Id> {
        self.messages.get(&channel)?.messages.iter().find(|m| m.local == LocalState::Delivered).map(|m| m.id)
    }

    // ------------------------------------------------------- read states

    pub fn is_channel_muted(&self, channel: Id) -> bool {
        let Some(c) = self.channels.get(&channel) else { return false };
        let Some(s) = self.guild_settings.get(&c.guild_id) else { return false };
        s.channel_overrides.iter().any(|o| o.muted && (o.channel_id == c.id || Some(o.channel_id) == c.parent_id))
    }

    pub fn is_guild_muted(&self, guild: Id) -> bool {
        self.guild_settings.get(&Some(guild)).is_some_and(|s| s.muted)
    }

    pub fn is_unread(&self, channel: Id) -> bool {
        let Some(last) = self.channels.get(&channel).and_then(|c| c.last_message_id) else {
            return false;
        };
        match self.read_states.get(&channel) {
            Some(rs) => rs.last_message_id.is_none_or(|l| last > l),
            None => false,
        }
    }

    pub fn mention_count(&self, channel: Id) -> u32 {
        self.read_states.get(&channel).map_or(0, |rs| rs.mention_count)
    }

    /// (has unread, mention count) for a guild, honoring mutes and permissions.
    pub fn guild_unread(&self, guild: &Guild) -> (bool, u32) {
        let mut unread = false;
        let mut mentions = 0;
        let muted = self.is_guild_muted(guild.id);
        for id in &guild.channels {
            let Some(c) = self.channels.get(id) else { continue };
            if !c.is_text_like() || c.is_voice() || !self.can_view(guild, c) {
                continue;
            }
            mentions += self.mention_count(*id);
            if !muted && !unread && !self.is_channel_muted(*id) && self.is_unread(*id) {
                unread = true;
            }
        }
        (unread, mentions)
    }

    pub fn dm_mentions(&self) -> u32 {
        self.private_channels.iter().map(|c| self.mention_count(*c)).sum()
    }

    /// Updates the local read state to "everything read" and returns what to
    /// send to Discord, or `None` if the channel is already read.
    pub fn mark_read(&mut self, channel: Id) -> Option<AckRequest> {
        let c = self.channels.get(&channel)?;
        let newest_cached = self
            .messages
            .get(&channel)
            .and_then(|cm| cm.messages.iter().rev().find(|m| m.local == LocalState::Delivered).map(|m| m.id));
        let last = c.last_message_id.max(newest_cached)?;
        let mut flags = 0;
        if c.guild_id.is_some() {
            flags |= 1;
        }
        if c.is_thread() {
            flags |= 2;
        }
        let lv = days_since_discord_epoch();
        let rs = self.read_state_entry(channel);
        let already = rs.last_message_id.is_some_and(|l| l >= last) && rs.mention_count == 0;
        if already {
            return None;
        }
        let send_flags = (rs.flags.unwrap_or(0) != flags).then_some(flags);
        let send_lv = (rs.last_viewed != Some(lv)).then_some(lv);
        rs.last_message_id = Some(last);
        rs.mention_count = 0;
        rs.flags = Some(flags);
        rs.last_viewed = Some(lv);
        Some(AckRequest { channel, message: last, flags: send_flags, last_viewed: send_lv })
    }

    // ------------------------------------------------------- permissions

    fn base_permissions(&self, guild: &Guild) -> u64 {
        let Some(me) = self.my_id() else { return 0 };
        if guild.owner_id == Some(me) {
            return permission::ALL;
        }
        let mut p = guild.roles.get(&guild.id).map_or(0, |r| r.permissions);
        for r in &guild.my_roles {
            if let Some(role) = guild.roles.get(r) {
                p |= role.permissions;
            }
        }
        if p & permission::ADMINISTRATOR != 0 { permission::ALL } else { p }
    }

    pub fn permissions(&self, guild: &Guild, channel: &Channel) -> u64 {
        let mut p = self.base_permissions(guild);
        if p == permission::ALL {
            return p;
        }
        let Some(me) = self.my_id() else { return 0 };
        let ows = &channel.permission_overwrites;
        if let Some(o) = ows.iter().find(|o| o.id == guild.id) {
            p = (p & !o.deny) | o.allow;
        }
        let (mut allow, mut deny) = (0, 0);
        for o in ows.iter().filter(|o| o.kind == 0 && guild.my_roles.contains(&o.id)) {
            allow |= o.allow;
            deny |= o.deny;
        }
        p = (p & !deny) | allow;
        if let Some(o) = ows.iter().find(|o| o.kind == 1 && o.id == me) {
            p = (p & !o.deny) | o.allow;
        }
        p
    }

    pub fn can_view(&self, guild: &Guild, channel: &Channel) -> bool {
        self.permissions(guild, channel) & permission::VIEW_CHANNEL != 0
    }

    /// Visible channels of a guild in display order; empty categories hidden.
    pub fn visible_channels(&self, guild: &Guild) -> Vec<&Channel> {
        let all: Vec<&Channel> = guild.channels.iter().filter_map(|id| self.channels.get(id)).collect();
        let visible: Vec<&Channel> = all
            .into_iter()
            .filter(|c| c.kind == channel_type::GUILD_CATEGORY || (!c.is_thread() && self.can_view(guild, c)))
            .collect();
        let has_children: HashSet<Id> = visible.iter().filter_map(|c| c.parent_id).collect();
        visible.into_iter().filter(|c| c.kind != channel_type::GUILD_CATEGORY || has_children.contains(&c.id)).collect()
    }

    // ----------------------------------------------------------- names

    pub fn channel_name(&self, c: &Channel) -> String {
        if let Some(n) = c.name.as_ref().filter(|n| !n.is_empty()) {
            return n.clone();
        }
        if c.is_private() {
            let names: Vec<&str> =
                c.recipient_ids.iter().filter_map(|id| self.users.get(id).map(|u| u.display_name())).collect();
            if !names.is_empty() {
                return names.join(", ");
            }
        }
        format!("channel {}", c.id)
    }

    /// The name shown above a message: server nickname, display name, username.
    pub fn author_name(&self, m: &Message) -> String {
        m.member.as_ref().and_then(|mm| mm.nick.clone()).unwrap_or_else(|| m.author.display_name().to_string())
    }

    /// Color of the highest colored role of a message's author.
    pub fn author_color(&self, m: &Message) -> Option<u32> {
        let g = self.guild(m.guild_id?)?;
        let roles = &m.member.as_ref()?.roles;
        roles.iter().filter_map(|r| g.roles.get(r)).filter(|r| r.color != 0).max_by_key(|r| r.position).map(|r| r.color)
    }

    // ------------------------------------------------------ notifications

    pub fn take_notifications(&mut self) -> Vec<Notification> {
        std::mem::take(&mut self.notifications)
    }

    fn queue_notification(&mut self, m: &Message) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if now_ms.saturating_sub(m.id.timestamp_ms()) > NOTIFY_MAX_AGE_MS {
            return;
        }
        let author = self.author_name(m);
        let Some(c) = self.channels.get(&m.channel_id) else { return };
        let title = match c.guild_id.and_then(|g| self.guild(g)) {
            Some(g) => format!("{author} in #{} ({})", self.channel_name(c), g.name),
            None if c.kind == crate::model::channel_type::GROUP_DM => format!("{author} in {}", self.channel_name(c)),
            None => author,
        };
        let mut body = self.plain_content(m);
        if body.chars().count() > 300 {
            body = body.chars().take(299).collect::<String>() + "…";
        }
        self.notifications.push(Notification { channel: m.channel_id, guild: c.guild_id, title, body });
        let excess = self.notifications.len().saturating_sub(MAX_PENDING_NOTIFICATIONS);
        self.notifications.drain(..excess);
    }

    /// Message text with mentions, channels and custom emoji spelled out.
    pub fn plain_content(&self, m: &Message) -> String {
        let mut out = String::new();
        let mut rest = m.content.as_str();
        while let Some(start) = rest.find('<') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            let Some(end) = after.find('>').filter(|e| *e <= 80) else {
                out.push('<');
                rest = after;
                continue;
            };
            let inner = &after[..end];
            let replaced = if let Some(id) = inner.strip_prefix("@&").and_then(|s| s.parse::<Id>().ok()) {
                let guild = m.guild_id.or_else(|| self.channels.get(&m.channel_id).and_then(|c| c.guild_id));
                let name = guild.and_then(|g| self.guild(g)).and_then(|g| g.roles.get(&id)).map(|r| r.name.clone());
                Some(format!("@{}", name.unwrap_or_else(|| "role".into())))
            } else if let Some(id) = inner.strip_prefix('@').and_then(|s| s.trim_start_matches('!').parse::<Id>().ok())
            {
                let name = m
                    .mentions
                    .iter()
                    .find(|u| u.id == id)
                    .map(|u| u.display_name().to_string())
                    .or_else(|| self.users.get(&id).map(|u| u.display_name().to_string()));
                Some(format!("@{}", name.unwrap_or_else(|| "someone".into())))
            } else if let Some(id) = inner.strip_prefix('#').and_then(|s| s.parse::<Id>().ok()) {
                Some(format!("#{}", self.channels.get(&id).map_or("channel".into(), |c| self.channel_name(c))))
            } else if inner.starts_with(':') || inner.starts_with("a:") {
                inner.trim_start_matches("a:").trim_start_matches(':').split(':').next().map(|n| format!(":{n}:"))
            } else {
                None
            };
            match replaced {
                Some(r) => out.push_str(&r),
                None => {
                    out.push('<');
                    out.push_str(inner);
                    out.push('>');
                }
            }
            rest = &after[end + 1..];
        }
        out.push_str(rest);
        if out.trim().is_empty() {
            if !m.attachments.is_empty() {
                return "sent an attachment".into();
            }
            if !m.sticker_items.is_empty() {
                return "sent a sticker".into();
            }
        }
        out
    }

    // ------------------------------------------------------------- voice

    fn set_voice_state(&mut self, guild: Id, mut vs: VoiceState) {
        if let Some(u) = vs.member.as_ref().and_then(|m| m.user.as_ref()) {
            self.remember_user(u);
        }
        vs.guild_id = Some(guild);
        let states = self.voice_states.entry(guild).or_default();
        if vs.channel_id.is_some() {
            states.insert(vs.user_id, vs);
        } else {
            states.remove(&vs.user_id);
        }
    }

    /// People in a voice channel, sorted by name.
    pub fn voice_members(&self, guild: Id, channel: Id) -> Vec<&VoiceState> {
        let mut v: Vec<&VoiceState> = self
            .voice_states
            .get(&guild)
            .map(|m| m.values().filter(|vs| vs.channel_id == Some(channel)).collect())
            .unwrap_or_default();
        v.sort_by_key(|vs| self.voice_name(vs).to_lowercase());
        v
    }

    pub fn voice_name(&self, vs: &VoiceState) -> String {
        vs.member
            .as_ref()
            .and_then(|m| m.nick.clone())
            .or_else(|| self.users.get(&vs.user_id).map(|u| u.display_name().to_string()))
            .unwrap_or_else(|| format!("user {}", vs.user_id))
    }

    /// This connection's own voice state, if it is in a voice channel.
    pub fn my_voice(&self) -> Option<&VoiceState> {
        let me = self.my_id()?;
        let session = self.session_id.as_deref()?;
        self.voice_states.values().filter_map(|m| m.get(&me)).find(|vs| vs.session_id == session)
    }

    pub fn prune_typing(&mut self) -> bool {
        let now = Instant::now();
        let mut changed = false;
        for list in self.typing.values_mut() {
            let before = list.len();
            list.retain(|t| t.until > now);
            changed |= before != list.len();
        }
        changed
    }
}

fn my_roles_from(members: &[Member], me: Id) -> Option<Vec<Id>> {
    members.iter().find(|m| m.id() == Some(me)).map(|m| m.roles.clone())
}

fn insert_message(cm: &mut ChannelMessages, m: Message) {
    // Replace a pending local copy with the server's version.
    if let Some(n) = m.nonce_str()
        && let Some(pos) = cm
            .messages
            .iter()
            .position(|x| x.local != LocalState::Delivered && x.nonce_str().as_deref() == Some(n.as_str()))
    {
        cm.messages.remove(pos);
    }
    match cm.messages.binary_search_by_key(&m.id, |x| x.id) {
        Ok(i) => {
            if m.local == LocalState::Delivered {
                cm.messages[i] = m;
            }
        }
        Err(i) => cm.messages.insert(i, m),
    }
    if cm.messages.len() > MAX_CACHED_MESSAGES {
        let excess = cm.messages.len() - MAX_CACHED_MESSAGES;
        cm.messages.drain(..excess);
        cm.reached_start = false;
    }
}

/// Discord's sidebar order: uncategorized channels first, then categories by
/// position; within each group text channels before voice, by position.
fn sort_guild_channels(ids: &mut [Id], channels: &HashMap<Id, Channel>) {
    let key = |id: &Id| -> (i64, u64, u8, u8, i64, u64) {
        let Some(c) = channels.get(id) else { return (i64::MAX, id.0, 0, 0, 0, id.0) };
        let voice = u8::from(c.is_voice());
        if c.kind == channel_type::GUILD_CATEGORY {
            return (c.position, c.id.0, 0, 0, 0, 0);
        }
        match c.parent_id.and_then(|p| channels.get(&p)) {
            Some(p) => (p.position, p.id.0, 1, voice, c.position, c.id.0),
            None => (i64::MIN, 0, 1, voice, c.position, c.id.0),
        }
    };
    ids.sort_by_key(key);
}

#[cfg(test)]
mod tests {
    use super::*;

    const READY: &str = include_str!("../tests/fixtures/ready.json");
    const MESSAGES: &str = include_str!("../tests/fixtures/messages.json");

    fn store() -> Store {
        let mut st = Store::default();
        st.load_ready(serde_json::from_str(READY).expect("fixture READY parses"));
        st
    }

    fn msg(id: u64, channel: u64, author: u64, content: &str) -> String {
        format!(
            r#"{{"id":"{id}","channel_id":"{channel}","type":0,"content":"{content}","author":{{"id":"{author}","username":"u{author}"}},"timestamp":"2026-12-10T12:00:00+00:00","mentions":[]}}"#
        )
    }

    #[test]
    fn ready_loads_guilds_users_and_dms() {
        let st = store();
        assert_eq!(st.my_id(), Some(Id(100)));
        assert_eq!(st.guilds.len(), 2);
        assert_eq!(st.guilds[0].name, "Test Guild");
        assert_eq!(st.guilds[0].owner_id, Some(Id(101)));
        assert!(st.guilds[1].unavailable);
        // DMs sorted by most recent activity, names from recipients.
        assert_eq!(st.private_channels, vec![Id(4001), Id(4000)]);
        assert_eq!(st.channel_name(&st.channels[&Id(4001)]), "Alice, bob");
        assert_eq!(st.channel_name(&st.channels[&Id(4000)]), "Alice");
        // Only channel read states are kept.
        assert_eq!(st.read_states.len(), 2);
    }

    #[test]
    fn permissions_and_channel_order() {
        let st = store();
        let g = &st.guilds[0];
        let ids: Vec<Id> = st.visible_channels(g).iter().map(|c| c.id).collect();
        // rules is uncategorized so it comes first; mods-only and the Hidden
        // category are invisible; text before voice inside a category.
        assert_eq!(ids, vec![Id(3004), Id(3000), Id(3001), Id(3007), Id(3003)]);
    }

    #[test]
    fn roles_grant_access_and_admin_sees_all() {
        let mut st = store();
        st.guilds[0].my_roles = vec![Id(2000)];
        let g = st.guilds[0].clone();
        assert!(st.can_view(&g, &st.channels[&Id(3002)]));
        assert!(!st.can_view(&g, &st.channels[&Id(3006)]));
        st.guilds[0].roles.get_mut(&Id(2000)).unwrap().permissions = permission::ADMINISTRATOR;
        let g = st.guilds[0].clone();
        assert!(st.can_view(&g, &st.channels[&Id(3006)]));
    }

    #[test]
    fn unread_mentions_and_ack() {
        let mut st = store();
        let g = st.guilds[0].clone();
        assert!(st.is_unread(Id(3001)));
        assert_eq!(st.guild_unread(&g), (true, 1));

        // Someone mentions me: mention count goes up.
        let m = r#"{"id":"5010","channel_id":"3001","guild_id":"1000","type":0,"content":"hi <@100>","author":{"id":"101","username":"alice"},"timestamp":"2026-12-10T12:00:00+00:00","mentions":[{"id":"100","username":"tester"}]}"#.to_string();
        assert_eq!(st.apply("MESSAGE_CREATE", &m).unwrap(), Update::Messages(Id(3001)));
        assert_eq!(st.mention_count(Id(3001)), 2);
        assert_eq!(st.channels[&Id(3001)].last_message_id, Some(Id(5010)));

        // Reading the channel acks the newest message; flags already match.
        let ack = st.mark_read(Id(3001)).expect("unread channel needs an ack");
        assert_eq!(ack.message, Id(5010));
        assert_eq!(ack.flags, None);
        assert!(ack.last_viewed.is_some());
        assert!(!st.is_unread(Id(3001)));
        assert_eq!(st.mention_count(Id(3001)), 0);
        assert!(st.mark_read(Id(3001)).is_none());

        // DMs count every message as a mention.
        st.apply("MESSAGE_CREATE", &msg(6005, 4000, 101, "yo")).unwrap();
        assert_eq!(st.mention_count(Id(4000)), 1);
        assert_eq!(st.private_channels[0], Id(4000));
        // My own message marks the channel read.
        st.apply("MESSAGE_CREATE", &msg(6006, 4000, 100, "hey")).unwrap();
        assert_eq!(st.mention_count(Id(4000)), 0);
        assert!(!st.is_unread(Id(4000)));
    }

    #[test]
    fn muted_channels_do_not_mark_guild_unread() {
        let mut st = store();
        st.read_states.get_mut(&Id(3001)).unwrap().last_message_id = Some(Id(5005));
        st.read_states.get_mut(&Id(3001)).unwrap().mention_count = 0;
        st.read_states.insert(Id(3004), ReadState { id: Id(3004), last_message_id: Some(Id(1)), ..Default::default() });
        st.channels.get_mut(&Id(3004)).unwrap().last_message_id = Some(Id(9999));
        assert!(st.is_unread(Id(3004)));
        assert!(st.is_channel_muted(Id(3004)));
        let g = st.guilds[0].clone();
        assert_eq!(st.guild_unread(&g), (false, 0));
    }

    #[test]
    fn history_pending_and_edits() {
        let mut st = store();
        let msgs: Vec<Message> = serde_json::from_str(MESSAGES).unwrap();
        st.insert_history(Id(3001), msgs, 50);
        let cm = &st.messages[&Id(3001)];
        assert_eq!(cm.messages.len(), 4);
        assert!(cm.reached_start);
        assert!(cm.messages[2].referenced_message.is_some());

        // A pending message is replaced by the server copy with the same nonce.
        st.insert_pending(Message {
            id: Id(9_000_000),
            channel_id: Id(3001),
            content: "sending".into(),
            nonce: Some(serde_json::json!("777")),
            local: LocalState::Sending,
            ..Default::default()
        });
        assert_eq!(st.messages[&Id(3001)].messages.len(), 5);
        let echoed = r#"{"id":"5020","channel_id":"3001","type":0,"content":"sending","nonce":"777","author":{"id":"100","username":"tester"},"timestamp":"2026-12-10T12:00:00+00:00"}"#.to_string();
        st.apply("MESSAGE_CREATE", &echoed).unwrap();
        let cm = &st.messages[&Id(3001)];
        assert_eq!(cm.messages.len(), 5);
        assert!(cm.messages.iter().all(|m| m.local == LocalState::Delivered));

        st.apply(
            "MESSAGE_UPDATE",
            r#"{"id":"5020","channel_id":"3001","content":"edited","edited_timestamp":"2026-12-10T12:09:00+00:00"}"#,
        )
        .unwrap();
        let m = st.messages[&Id(3001)].messages.iter().find(|m| m.id == Id(5020)).unwrap();
        assert_eq!(m.content, "edited");
        assert!(m.edited_timestamp.is_some());

        st.apply("MESSAGE_DELETE", r#"{"id":"5020","channel_id":"3001"}"#).unwrap();
        assert_eq!(st.messages[&Id(3001)].messages.len(), 4);
    }

    #[test]
    fn typing_passive_updates_and_roles() {
        let mut st = store();
        st.apply("TYPING_START", r#"{"channel_id":"3001","user_id":"101","timestamp":1}"#).unwrap();
        assert_eq!(st.typing[&Id(3001)][0].name, "Alice");
        st.apply("TYPING_START", r#"{"channel_id":"3001","user_id":"100","timestamp":1}"#).unwrap();
        assert_eq!(st.typing[&Id(3001)].len(), 1, "own typing is ignored");

        st.apply("PASSIVE_UPDATE_V2", r#"{"guild_id":"1000","updated_channels":[{"id":"3004","last_message_id":"7000"}],"updated_voice_states":[],"removed_voice_states":[],"updated_members":[]}"#).unwrap();
        assert_eq!(st.channels[&Id(3004)].last_message_id, Some(Id(7000)));

        st.apply(
            "GUILD_MEMBER_UPDATE",
            r#"{"guild_id":"1000","user":{"id":"100","username":"tester"},"roles":["2000"]}"#,
        )
        .unwrap();
        assert_eq!(st.guilds[0].my_roles, vec![Id(2000)]);

        st.apply(
            "CHANNEL_CREATE",
            r#"{"id":"3010","type":0,"guild_id":"1000","name":"new-channel","position":0,"parent_id":"3000"}"#,
        )
        .unwrap();
        let g = st.guilds[0].clone();
        assert!(st.visible_channels(&g).iter().any(|c| c.id == Id(3010)));

        // Unknown events and unknown fields are ignored.
        assert_eq!(st.apply("SOME_NEW_EVENT", r#"{"x":1}"#).unwrap(), Update::None);
    }
}

#[cfg(test)]
mod voice_tests {
    use super::*;

    const READY: &str = include_str!("../tests/fixtures/ready.json");

    #[test]
    fn voice_states_from_all_sources() {
        let mut st = Store::default();
        st.load_ready(serde_json::from_str(READY).unwrap());
        assert_eq!(st.session_id.as_deref(), Some("abc"));

        // Initial voice states arrive in READY_SUPPLEMENTAL.
        st.apply(
            "READY_SUPPLEMENTAL",
            r#"{"guilds":[{"id":"1000","voice_states":[{"user_id":"101","channel_id":"3003","session_id":"x","self_mute":true,"deaf":false,"mute":false,"self_deaf":false,"self_video":false,"suppress":false}]}],"merged_members":[[]]}"#,
        )
        .unwrap();
        let members = st.voice_members(Id(1000), Id(3003));
        assert_eq!(members.len(), 1);
        assert_eq!(st.voice_name(members[0]), "Alice");
        assert!(members[0].self_mute);

        // Someone new joins, with member info for their name.
        let upd = st
            .apply(
                "VOICE_STATE_UPDATE",
                r#"{"guild_id":"1000","channel_id":"3003","user_id":"102","session_id":"y","member":{"user":{"id":"102","username":"bob"},"nick":"Bobby","roles":[]},"deaf":false,"mute":false,"self_deaf":true,"self_mute":true,"self_video":false,"suppress":false}"#,
            )
            .unwrap();
        assert_eq!(upd, Update::Voice(Id(1000)));
        let names: Vec<String> = st.voice_members(Id(1000), Id(3003)).iter().map(|v| st.voice_name(v)).collect();
        assert_eq!(names, vec!["Alice", "Bobby"]);

        // Our own state only counts for this gateway session.
        st.apply(
            "VOICE_STATE_UPDATE",
            r#"{"guild_id":"1000","channel_id":"3003","user_id":"100","session_id":"other-device"}"#,
        )
        .unwrap();
        assert!(st.my_voice().is_none());
        st.apply("VOICE_STATE_UPDATE", r#"{"guild_id":"1000","channel_id":"3003","user_id":"100","session_id":"abc"}"#)
            .unwrap();
        assert_eq!(st.my_voice().and_then(|v| v.channel_id), Some(Id(3003)));

        // Leaving (channel null) removes the state; passive updates too.
        st.apply("VOICE_STATE_UPDATE", r#"{"guild_id":"1000","channel_id":null,"user_id":"100","session_id":"abc"}"#)
            .unwrap();
        assert!(st.my_voice().is_none());
        st.apply(
            "PASSIVE_UPDATE_V2",
            r#"{"guild_id":"1000","updated_channels":[],"updated_voice_states":[],"removed_voice_states":["101"],"updated_members":[]}"#,
        )
        .unwrap();
        assert_eq!(st.voice_members(Id(1000), Id(3003)).len(), 1);
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    const READY: &str = include_str!("../tests/fixtures/ready.json");

    fn msg(id: Id, channel: u64, author: u64, content: &str, mentions: &str) -> String {
        format!(
            r#"{{"id":"{id}","channel_id":"{channel}","type":0,"content":"{content}","author":{{"id":"{author}","username":"u{author}","global_name":"User {author}"}},"timestamp":"2026-12-10T12:00:00+00:00","mentions":{mentions}}}"#
        )
    }

    #[test]
    fn queues_dms_and_mentions_only() {
        let mut st = Store::default();
        st.load_ready(serde_json::from_str(READY).unwrap());
        // A fresh DM from Alice.
        st.apply("MESSAGE_CREATE", &msg(Id::now(), 4000, 101, "hi there", "[]")).unwrap();
        // A plain guild message: no notification.
        st.apply("MESSAGE_CREATE", &msg(Id(Id::now().0 + 1), 3001, 101, "no ping", "[]")).unwrap();
        // A mention in a guild channel, spelled out in the body.
        let ping = msg(
            Id(Id::now().0 + 2),
            3001,
            101,
            "hey <@100> see <#3004>",
            r#"[{"id":"100","username":"tester","global_name":"Tester"}]"#,
        );
        st.apply("MESSAGE_CREATE", &ping).unwrap();
        // Old (replayed) and own messages never notify.
        st.apply("MESSAGE_CREATE", &msg(Id(5050), 4000, 101, "old", "[]")).unwrap();
        st.apply("MESSAGE_CREATE", &msg(Id(Id::now().0 + 3), 4000, 100, "mine", "[]")).unwrap();

        let n = st.take_notifications();
        assert_eq!(n.len(), 2, "{n:?}");
        assert_eq!(n[0].title, "User 101");
        assert_eq!(n[0].body, "hi there");
        assert_eq!(n[1].title, "User 101 in #general (Test Guild)");
        assert_eq!(n[1].body, "hey @Tester see #rules");
        assert!(st.take_notifications().is_empty());
    }
}
