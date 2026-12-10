//! Application state and input handling.

use crate::config::{Config, Key};
use crate::input::LineEditor;
use crate::settings::{self, SettingsView};
use crate::ui;
use anyhow::Result;
use chinwag_core::model::{GoLiveStream, StreamDelete, StreamServer, VoiceServer, channel_type};
use chinwag_core::store::{Store, Update};
use chinwag_core::{Client, Event, Id};
use chinwag_stream::{
    AudioApp, AudioCapture, AudioSource, AudioTarget, CaptureError, FrameSource, ScreenCapture, StreamEvent,
    StreamInfo, StreamSession, StreamSettings, StreamViewer, TestPattern, TestTone, WatchEvent,
};
use chinwag_voice::{ConnectInfo, DeviceChoice, MicTest, StreamAudioOut, VoiceEvent, VoiceSession, VoiceSettings};
use crossterm::event::{Event as TermEvent, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::widgets::ListState;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const TYPING_EVERY: Duration = Duration::from_secs(8);
const ACK_DELAY: Duration = Duration::from_millis(800);
const STATUS_FOR: Duration = Duration::from_secs(6);
/// Automatic rejoins of a stuck call allowed per `REJOIN_WINDOW`.
const MAX_REJOINS: usize = 3;
const REJOIN_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Pause between leaving and rejoining a stuck call.
const REJOIN_PAUSE: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Guilds,
    Channels,
    Messages,
    Input,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compose {
    New,
    Reply(Id),
    Edit(Id),
}

#[derive(Debug, Clone)]
pub enum Conn {
    Connecting,
    Online,
    Offline(String),
    Failed(String),
}

/// Results of background tasks.
pub enum AppMsg {
    Error(String),
    History(Id, Result<usize, String>),
    /// A voice connection attempt finished (tagged with the attempt number).
    VoiceReady(u64, Result<VoiceSession, String>),
    Voice(u64, VoiceEvent),
    Stream(u64, StreamEvent),
    /// The screen-share dialog finished.
    Capture(Result<ScreenCapture, CaptureError>),
    /// Time to rejoin a stuck call (guild, channel).
    Rejoin(Id, Id),
    /// Programs playing audio, for the stream audio picker.
    AudioApps(Result<Vec<AudioApp>, String>),
    Watch(u64, WatchEvent),
    /// The stream window was closed (tagged with the watch attempt).
    WatchWindowClosed(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchPhase {
    /// Asked Discord to join the stream.
    Requested,
    /// Connected; waiting for the first picture.
    Connecting,
    Watching,
}

/// Someone else's stream we're watching.
pub struct Watching {
    pub key: String,
    pub user: Id,
    pub name: String,
    pub phase: WatchPhase,
    pub size: Option<(usize, usize)>,
    pub paused: bool,
    /// Show the picture inside chinwag's chat pane (V toggles).
    pub inline: bool,
    rtc_server_id: Option<Id>,
    server: Option<(String, String)>,
    viewer: Option<StreamViewer>,
    window: Option<crate::video_window::VideoWindow>,
    seq: u64,
}

/// What sound goes along with a screen share.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioChoice {
    None,
    Desktop,
    App(String),
    /// Beeps, for testing (with CHINWAG_STREAM_SOURCE=test).
    Tone,
}

impl AudioChoice {
    pub fn label(&self) -> String {
        match self {
            AudioChoice::None => "Screen only".into(),
            AudioChoice::Desktop => "Screen + all desktop audio".into(),
            AudioChoice::App(name) => format!("Screen + {name}"),
            AudioChoice::Tone => "Screen + test tone".into(),
        }
    }

    /// Short name for the status bar.
    fn short(&self) -> Option<String> {
        match self {
            AudioChoice::None => None,
            AudioChoice::Desktop => Some("desktop audio".into()),
            AudioChoice::App(name) => Some(format!("{name} audio")),
            AudioChoice::Tone => Some("test tone".into()),
        }
    }
}

/// The "what sound to share?" list shown when starting a screen share.
pub struct AudioPicker {
    pub items: Vec<(AudioChoice, String)>,
    pub selected: usize,
    /// Still asking PipeWire which programs play audio.
    pub loading: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamPhase {
    /// Asked Discord to create the stream.
    Requested,
    /// Connected to the stream server; waiting for E2EE before sending.
    Starting,
    Live,
}

/// Our Go Live stream.
pub struct GoLive {
    pub key: String,
    pub phase: StreamPhase,
    pub paused: bool,
    pub viewers: usize,
    /// "test pattern" or "screen".
    pub source_name: &'static str,
    /// What sound is shared, for the status bar.
    pub audio_name: Option<String>,
    audio: Option<Box<dyn AudioSource>>,
    rtc_server_id: Option<Id>,
    server: Option<(String, String)>,
    session: Option<StreamSession>,
    /// The picture source, handed to the session once it starts.
    source: Option<Box<dyn FrameSource>>,
    seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoicePhase {
    /// Asked Discord to join; waiting for the voice server.
    Joining,
    Connecting,
    Connected,
}

pub struct VoiceCall {
    pub guild: Id,
    pub channel: Id,
    pub phase: VoicePhase,
    pub speaking: HashSet<Id>,
    pub self_speaking: bool,
    server: Option<VoiceServer>,
    session: Option<VoiceSession>,
    connecting: bool,
    seq: u64,
}

impl VoiceCall {
    fn new(guild: Id, channel: Id) -> Self {
        Self {
            guild,
            channel,
            phase: VoicePhase::Joining,
            speaking: HashSet::new(),
            self_speaking: false,
            server: None,
            session: None,
            connecting: false,
            seq: 0,
        }
    }
}

#[cfg(test)]
impl Watching {
    pub fn for_test(name: &str, inline: bool) -> Self {
        Watching {
            key: String::new(),
            user: Id(1),
            name: name.into(),
            phase: WatchPhase::Connecting,
            size: None,
            paused: false,
            inline,
            rtc_server_id: None,
            server: None,
            viewer: None,
            window: None,
            seq: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    Category,
    Text,
    Voice,
    /// Someone connected to the voice channel above.
    VoiceMember,
    /// Forum/media/directory channels, which have no message list.
    Forum,
    Dm,
}

pub struct Entry {
    pub id: Id,
    pub label: String,
    pub kind: EntryKind,
    pub unread: bool,
    pub mentions: u32,
    pub muted: bool,
    pub deaf: bool,
    pub speaking: bool,
    /// Streaming with Go Live.
    pub live: bool,
}

impl Entry {
    pub fn selectable(&self) -> bool {
        match self.kind {
            EntryKind::Category => false,
            // Streaming people can be selected to watch them.
            EntryKind::VoiceMember => self.live,
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchKind {
    Dm,
    Text,
    Voice,
    Server,
}

#[derive(Debug, Clone)]
pub struct SwitchItem {
    pub kind: SwitchKind,
    pub id: Id,
    pub guild: Option<Id>,
    pub label: String,
    pub detail: String,
    pub unread: bool,
    pub mentions: u32,
}

/// The Ctrl+K quick switcher.
pub struct Switcher {
    pub query: LineEditor,
    pub selected: usize,
    pub items: Vec<SwitchItem>,
}

const SWITCH_LIMIT: usize = 12;

pub struct App {
    pub client: Client,
    pub switcher: Option<Switcher>,
    pub config: Config,
    /// The settings screen, when open.
    pub settings: Option<SettingsView>,
    /// Recent automatic rejoins of stuck calls.
    rejoins: Vec<Instant>,
    pub persist_token: bool,
    pub focus: Focus,
    /// 0 = Direct Messages, n = guilds[n - 1].
    pub guild_idx: usize,
    pub guild_list: ListState,
    pub channel_idx: usize,
    pub channel_list: ListState,
    pub open: Option<Id>,
    pub msg_sel: Option<Id>,
    /// Lines scrolled up from the bottom of the message view.
    pub scroll: usize,
    pub msg_height: usize,
    pub last_view: (Option<Id>, Option<Id>, usize),
    pub want_history: bool,
    pub input: LineEditor,
    pub compose: Compose,
    pub confirm_delete: Option<(Id, Id)>,
    pub status: Option<(String, bool, Instant)>,
    pub conn: Conn,
    pub show_help: bool,
    pub term_focused: bool,
    pub voice: Option<VoiceCall>,
    pub stream: Option<GoLive>,
    /// A stream we're watching.
    pub watching: Option<Watching>,
    /// Where the ui put the kitty-graphics picture this frame.
    pub kitty_area: Option<ratatui::layout::Rect>,
    kitty: crate::graphics::KittyView,
    /// Picture number last drawn inline (to redraw only for new pictures).
    inline_drawn: u64,
    /// Where a watched stream's sound goes: the current call's speakers.
    stream_sound: std::sync::Arc<std::sync::Mutex<Option<StreamAudioOut>>>,
    /// The screen-share dialog is open.
    pub picking_screen: bool,
    /// Choosing the sound to share (before the screen-share dialog).
    pub audio_picker: Option<AudioPicker>,
    /// The sound chosen for the screen share being set up.
    share_audio: AudioChoice,
    /// The last sound chosen this run, preselected next time.
    last_audio: AudioChoice,
    pub voice_muted: bool,
    pub voice_deaf: bool,
    voice_seq: u64,
    loading: HashSet<Id>,
    subscribed: HashSet<Id>,
    last_typing: Option<(Id, Instant)>,
    ack_due: Option<(Id, Instant)>,
    quit: bool,
    tx: mpsc::UnboundedSender<AppMsg>,
}

impl App {
    pub fn new(client: Client, config: Config, persist_token: bool, tx: mpsc::UnboundedSender<AppMsg>) -> Self {
        Self {
            client,
            switcher: None,
            config,
            settings: None,
            rejoins: Vec::new(),
            persist_token,
            focus: Focus::Guilds,
            guild_idx: 0,
            guild_list: ListState::default(),
            channel_idx: 0,
            channel_list: ListState::default(),
            open: None,
            msg_sel: None,
            scroll: 0,
            msg_height: 20,
            last_view: (None, None, 0),
            want_history: false,
            input: LineEditor::default(),
            compose: Compose::New,
            confirm_delete: None,
            status: None,
            conn: Conn::Connecting,
            show_help: false,
            term_focused: true,
            voice: None,
            stream: None,
            watching: None,
            stream_sound: Default::default(),
            kitty_area: None,
            kitty: Default::default(),
            inline_drawn: 0,
            picking_screen: false,
            audio_picker: None,
            share_audio: AudioChoice::None,
            last_audio: AudioChoice::None,
            voice_muted: false,
            voice_deaf: false,
            voice_seq: 0,
            loading: HashSet::new(),
            subscribed: HashSet::new(),
            last_typing: None,
            ack_due: None,
            quit: false,
            tx,
        }
    }

    pub fn info(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), false, Instant::now()));
    }

    pub fn error(&mut self, msg: impl Into<String>) {
        self.status = Some((msg.into(), true, Instant::now()));
    }

    pub fn status_text(&self) -> Option<(&str, bool)> {
        if let Some((m, e, t)) = &self.status
            && t.elapsed() < STATUS_FOR
        {
            return Some((m, *e));
        }
        None
    }

    pub async fn run(
        mut self,
        terminal: &mut DefaultTerminal,
        term_events: &mut EventStream,
        mut client_events: mpsc::UnboundedReceiver<Event>,
        mut app_rx: mpsc::UnboundedReceiver<AppMsg>,
    ) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        // Redraws the mic level meter while the settings are open.
        let mut meter_tick = tokio::time::interval(Duration::from_millis(50));
        meter_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut dirty = true;
        while !self.quit {
            if dirty {
                terminal.draw(|f| ui::draw(f, &mut self))?;
                self.flush_kitty();
                dirty = false;
                if std::mem::take(&mut self.want_history)
                    && let Some(ch) = self.open
                {
                    self.request_history(ch);
                }
            }
            tokio::select! {
                ev = term_events.next() => match ev {
                    Some(Ok(e)) => { self.on_terminal(e); dirty = true; }
                    Some(Err(e)) => return Err(e.into()),
                    None => break,
                },
                ev = client_events.recv(), if !matches!(self.conn, Conn::Failed(_)) => {
                    match ev {
                        Some(ev) => {
                            self.on_client(ev);
                            while let Ok(ev) = client_events.try_recv() {
                                self.on_client(ev);
                            }
                            self.drain_notifications();
                            self.refresh_switcher(false);
                        }
                        None => {
                            self.conn = Conn::Failed("the connection task stopped unexpectedly (see the log)".into());
                        }
                    }
                    dirty = true;
                }
                Some(m) = app_rx.recv() => { self.on_app_msg(m); dirty = true; }
                _ = tick.tick() => { dirty |= self.on_tick(); }
                _ = meter_tick.tick(), if self.settings.is_some() || self.inline_video() => {
                    if self.settings.is_some() {
                        dirty = true;
                    }
                    let n = self.watch_frames().map_or(0, |f| f.counter());
                    if n != self.inline_drawn {
                        self.inline_drawn = n;
                        dirty = true;
                    }
                }
            }
        }
        self.settings = None;
        self.stop_watching();
        self.kitty_area = None;
        self.flush_kitty();
        self.stop_stream();
        self.leave_voice();
        self.client.shutdown();
        Ok(())
    }

    // ------------------------------------------------------------ events

    fn on_client(&mut self, ev: Event) {
        match ev {
            Event::Connecting => {
                if !matches!(self.conn, Conn::Online) {
                    self.conn = Conn::Connecting;
                }
            }
            Event::Ready => {
                self.conn = Conn::Online;
                self.loading.clear();
                self.subscribed.clear();
                // A new gateway session invalidates voice and stream connections.
                self.stream = None;
                self.watching = None;
                if let Some((guild, channel)) = self.voice.as_ref().map(|c| (c.guild, c.channel)) {
                    self.voice = Some(VoiceCall::new(guild, channel));
                    self.send_voice_state();
                }
                if let Some(ch) = self.open {
                    self.request_history(ch);
                    let guild = self.client.store().channels.get(&ch).and_then(|c| c.guild_id);
                    if let Some(g) = guild {
                        self.subscribe(g);
                    }
                }
            }
            Event::Resumed => self.conn = Conn::Online,
            Event::Disconnected { reason, retry_in } => {
                self.conn = Conn::Offline(format!("{reason}; retrying in {}s", retry_in.as_secs().max(1)));
            }
            Event::Fatal(msg) => {
                self.conn = Conn::Failed(msg.clone());
                self.error(msg.clone());
                if msg.contains("authentication failed") && self.persist_token {
                    tokio::spawn(async {
                        if let Err(e) = crate::auth::delete_token().await {
                            tracing::warn!("could not remove rejected token: {e:#}");
                        }
                    });
                }
            }
            Event::TokenRefreshed(tok) => {
                if self.persist_token {
                    let tx = self.tx.clone();
                    tokio::spawn(async move {
                        if let Err(e) = crate::auth::save_token(tok).await {
                            let _ = tx.send(AppMsg::Error(format!("Could not save the refreshed token: {e:#}")));
                        }
                    });
                }
            }
            Event::VoiceServer(vs) => self.on_voice_server(vs),
            Event::Stream(st) => self.on_stream(st),
            Event::StreamServer(ss) => self.on_stream_server(ss),
            Event::StreamDelete(sd) => self.on_stream_delete(sd),
            Event::Update(Update::Voice(g)) => self.on_voice_state(g),
            Event::Update(u) => {
                let open = self.open;
                let touches_open = matches!(u, Update::Messages(c) | Update::ReadState(c) if Some(c) == open);
                if touches_open {
                    self.schedule_ack();
                }
            }
        }
    }

    fn on_app_msg(&mut self, m: AppMsg) {
        match m {
            AppMsg::Error(e) => self.error(e),
            AppMsg::VoiceReady(seq, res) => self.on_voice_ready(seq, res),
            AppMsg::Voice(seq, ev) => self.on_voice_event(seq, ev),
            AppMsg::Stream(seq, ev) => self.on_stream_event(seq, ev),
            AppMsg::Capture(res) => self.on_capture(res),
            AppMsg::Rejoin(guild, channel) => self.finish_rejoin(guild, channel),
            AppMsg::AudioApps(res) => self.on_audio_apps(res),
            AppMsg::Watch(seq, ev) => self.on_watch_event(seq, ev),
            AppMsg::WatchWindowClosed(seq) => {
                if self.watching.as_ref().is_some_and(|w| w.seq == seq) {
                    self.stop_watching();
                    self.info("Stopped watching");
                }
            }
            AppMsg::History(ch, res) => {
                self.loading.remove(&ch);
                match res {
                    Ok(_) => {
                        if Some(ch) == self.open {
                            self.schedule_ack();
                        }
                    }
                    Err(e) => self.error(format!("Could not load messages: {e}")),
                }
            }
        }
    }

    fn on_tick(&mut self) -> bool {
        let mut redraw = self.client.store_mut().prune_typing();
        if let Some((ch, at)) = self.ack_due
            && Instant::now() >= at
        {
            self.ack_due = None;
            if self.term_focused && Some(ch) == self.open {
                let c = self.client.clone();
                tokio::spawn(async move {
                    if let Err(e) = c.ack(ch).await {
                        tracing::warn!("ack failed: {e}");
                    }
                });
                redraw = true;
            }
        }
        if let Some((_, _, t)) = &self.status {
            let e = t.elapsed();
            if e >= STATUS_FOR && e < STATUS_FOR + Duration::from_millis(300) {
                redraw = true;
            }
        }
        redraw
    }

    fn on_terminal(&mut self, ev: TermEvent) {
        match ev {
            TermEvent::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            TermEvent::Paste(s) if self.switcher.is_some() => {
                if let Some(sw) = self.switcher.as_mut() {
                    sw.query.insert_str(&s.replace('\n', " "));
                }
                self.refresh_switcher(true);
            }
            TermEvent::Paste(s) => {
                if self.focus != Focus::Input {
                    self.focus = Focus::Input;
                }
                self.input.insert_str(&s);
            }
            TermEvent::FocusGained => {
                self.term_focused = true;
                self.schedule_ack();
            }
            TermEvent::FocusLost => self.term_focused = false,
            _ => {}
        }
    }

    // -------------------------------------------------------------- keys

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && k.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if ctrl && k.code == KeyCode::Char('k') {
            if self.switcher.take().is_none() {
                self.switcher = Some(Switcher { query: LineEditor::default(), selected: 0, items: Vec::new() });
                self.refresh_switcher(true);
            }
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.switcher.is_some() {
            return self.on_switcher_key(k);
        }
        if self.settings.is_some() {
            return self.on_settings_key(k);
        }
        if self.audio_picker.is_some() {
            return self.on_audio_picker_key(k);
        }
        if let Some((ch, id)) = self.confirm_delete.take() {
            if k.code == KeyCode::Char('y') {
                let c = self.client.clone();
                let tx = self.tx.clone();
                tokio::spawn(async move {
                    if let Err(e) = c.delete_message(ch, id).await {
                        let _ = tx.send(AppMsg::Error(format!("Delete failed: {e}")));
                    }
                });
                self.msg_sel = None;
            } else {
                self.info("Delete cancelled");
            }
            return;
        }
        // Scrolling works from any pane.
        match k.code {
            KeyCode::PageUp => return self.scroll_by(self.msg_height as isize / 2),
            KeyCode::PageDown => return self.scroll_by(-(self.msg_height as isize / 2)),
            _ => {}
        }
        if self.focus == Focus::Input {
            return self.on_input_key(k);
        }
        match k.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char(',') => self.open_settings(),
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Char('i') | KeyCode::Char('a') => self.focus = Focus::Input,
            KeyCode::Char('m') => self.toggle_mute(),
            KeyCode::Char('D') => self.toggle_deaf(),
            KeyCode::Char('S') => self.toggle_stream(),
            KeyCode::Char('P') => self.toggle_stream_pause(),
            KeyCode::Char('V') => match self.watching.as_mut() {
                Some(w) => {
                    w.inline = !w.inline;
                    let msg = if w.inline { "Showing the stream here" } else { "Stream hidden here" };
                    self.info(msg);
                }
                None => self.info("V shows a stream you're watching inside chinwag"),
            },
            KeyCode::Char('W') => {
                if self.watching.is_some() {
                    self.stop_watching();
                    self.info("Stopped watching");
                } else {
                    self.info("Select someone marked LIVE in your voice channel and press Enter to watch");
                }
            }
            KeyCode::Char('X') => {
                if self.voice.is_some() {
                    self.leave_voice();
                    self.info("Left voice");
                }
            }
            KeyCode::Char('u') if ctrl => self.scroll_by(self.msg_height as isize / 2),
            KeyCode::Char('d') if ctrl => self.scroll_by(-(self.msg_height as isize / 2)),
            _ => match self.focus {
                Focus::Guilds => self.on_guilds_key(k),
                Focus::Channels => self.on_channels_key(k),
                Focus::Messages => self.on_messages_key(k),
                Focus::Input => {}
            },
        }
    }

    // -------------------------------------------------------- switcher

    fn on_switcher_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Some(sw) = self.switcher.as_mut() else { return };
        let n = sw.items.len();
        let mut changed = false;
        match k.code {
            KeyCode::Esc => {
                self.switcher = None;
                return;
            }
            KeyCode::Enter => {
                if let Some(item) = sw.items.get(sw.selected).cloned() {
                    self.switcher = None;
                    self.switch_to(item);
                }
                return;
            }
            KeyCode::Up | KeyCode::BackTab => sw.selected = sw.selected.checked_sub(1).unwrap_or(n.saturating_sub(1)),
            KeyCode::Char('p') if ctrl => sw.selected = sw.selected.checked_sub(1).unwrap_or(n.saturating_sub(1)),
            KeyCode::Down | KeyCode::Tab => sw.selected = if sw.selected + 1 >= n { 0 } else { sw.selected + 1 },
            KeyCode::Char('n') if ctrl => sw.selected = if sw.selected + 1 >= n { 0 } else { sw.selected + 1 },
            KeyCode::Backspace => {
                sw.query.backspace();
                changed = true;
            }
            KeyCode::Delete => {
                sw.query.delete();
                changed = true;
            }
            KeyCode::Left => sw.query.left(),
            KeyCode::Right => sw.query.right(),
            KeyCode::Home => sw.query.home(),
            KeyCode::End => sw.query.end(),
            KeyCode::Char('u') if ctrl => {
                sw.query.clear();
                changed = true;
            }
            KeyCode::Char('w') if ctrl => {
                sw.query.delete_word();
                changed = true;
            }
            KeyCode::Char(c) if !ctrl => {
                sw.query.insert_char(c);
                changed = true;
            }
            _ => {}
        }
        if changed {
            self.refresh_switcher(true);
        }
    }

    /// Recomputes switcher results; `reset` moves the selection to the top.
    fn refresh_switcher(&mut self, reset: bool) {
        let Some(query) = self.switcher.as_ref().map(|s| s.query.text().to_string()) else { return };
        let items = {
            let st = self.client.store();
            switch_results(&st, &query)
        };
        if let Some(sw) = self.switcher.as_mut() {
            sw.selected = if reset { 0 } else { sw.selected.min(items.len().saturating_sub(1)) };
            sw.items = items;
        }
    }

    fn switch_to(&mut self, item: SwitchItem) {
        let guild_idx = match item.guild {
            None => 0,
            Some(g) => match self.client.store().guilds.iter().position(|x| x.id == g) {
                Some(i) => i + 1,
                None => return,
            },
        };
        if guild_idx != self.guild_idx {
            self.guild_idx = guild_idx;
            self.channel_list = ListState::default();
        }
        if let Some(g) = item.guild {
            self.subscribe(g);
        }
        let entries = self.entries();
        match item.kind {
            SwitchKind::Server => {
                // Land on the first unread channel, or the first one.
                self.channel_idx = entries
                    .iter()
                    .position(|e| e.selectable() && (e.unread || e.mentions > 0))
                    .or_else(|| entries.iter().position(|e| e.selectable()))
                    .unwrap_or(0);
                self.focus = Focus::Channels;
            }
            SwitchKind::Voice => {
                // Never join voice from the switcher (that would turn the mic
                // on); just point at the channel so Enter joins deliberately.
                if let Some(i) = entries.iter().position(|e| e.id == item.id && e.selectable()) {
                    self.channel_idx = i;
                }
                self.focus = Focus::Channels;
                self.info("Press Enter to join this voice channel");
            }
            SwitchKind::Dm | SwitchKind::Text => {
                if let Some(i) = entries.iter().position(|e| e.id == item.id && e.selectable()) {
                    self.channel_idx = i;
                }
                self.open_channel(item.id);
            }
        }
    }

    // -------------------------------------------------------- settings

    fn open_settings(&mut self) {
        let (inputs, outputs) = chinwag_voice::list_devices();
        self.settings = Some(SettingsView::new(inputs, outputs));
        self.update_mic_test();
    }

    fn on_settings_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let big = k.modifiers.contains(KeyModifiers::SHIFT);
        let Some(view) = self.settings.as_mut() else { return };
        match k.code {
            KeyCode::Esc | KeyCode::Char('q' | ',') => {
                self.settings = None;
                return;
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => view.move_by(-1),
            KeyCode::Char('p') if ctrl => view.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => view.move_by(1),
            KeyCode::Char('n') if ctrl => view.move_by(1),
            KeyCode::Home | KeyCode::Char('g') => view.selected = 0,
            KeyCode::End | KeyCode::Char('G') => view.selected = Key::ALL.len() - 1,
            KeyCode::Left | KeyCode::Char('h') => self.change_setting(if big { -5 } else { -1 }),
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Enter | KeyCode::Char(' ') => {
                self.change_setting(if big { 5 } else { 1 })
            }
            KeyCode::Char('H') => self.change_setting(-5),
            KeyCode::Char('L') => self.change_setting(5),
            _ => {}
        }
        self.update_mic_test();
    }

    fn change_setting(&mut self, step: i32) {
        let Some(view) = self.settings.as_ref() else { return };
        let key = view.key();
        if !settings::adjust(&mut self.config, view, key, step) {
            return;
        }
        let note = self.apply_setting(key);
        let saved = self.config.save(key);
        if let Some(view) = self.settings.as_mut() {
            view.message = Some(match saved {
                Err(e) => (e, true),
                Ok(()) => match (note, self.config.path()) {
                    (Some(n), _) => (n, false),
                    (None, Some(p)) => (format!("Saved to {}", display_path(p)), false),
                    (None, None) => ("Changed for this run".into(), false),
                },
            });
        }
    }

    /// Puts a changed setting into effect. Returns a note for the user.
    fn apply_setting(&mut self, key: Key) -> Option<String> {
        let v = &self.config.settings.voice;
        let session = self.voice.as_ref().and_then(|c| c.session.as_ref());
        let test = self.settings.as_ref().and_then(|s| s.mic_test.as_ref());
        match key {
            Key::MicThreshold => {
                if let Some(s) = session {
                    s.set_threshold_db(v.mic_threshold_db);
                }
                if let Some(t) = test {
                    t.set_threshold_db(v.mic_threshold_db);
                }
            }
            Key::InputDevice | Key::OutputDevice => {
                if let Some(s) = session {
                    s.set_devices(self.device_choice());
                }
                if key == Key::InputDevice
                    && let Some(t) = test
                {
                    t.set_device(v.input_device.clone());
                }
            }
            Key::StreamQuality if self.stream.is_some() => {
                return Some("Saved; applies the next time you start a stream".into());
            }
            _ => {}
        }
        None
    }

    fn device_choice(&self) -> DeviceChoice {
        let v = &self.config.settings.voice;
        DeviceChoice { input: v.input_device.clone(), output: v.output_device.clone() }
    }

    /// Runs a local mic test for the level meter while a microphone setting
    /// is selected and there's no call (a call has its own meter).
    fn update_mic_test(&mut self) {
        let in_call = self.voice.as_ref().is_some_and(|c| c.session.is_some());
        let v = &self.config.settings.voice;
        let Some(view) = self.settings.as_mut() else { return };
        let wanted = !in_call && matches!(view.key(), Key::MicThreshold | Key::InputDevice);
        match (wanted, view.mic_test.is_some()) {
            (true, false) => view.mic_test = Some(MicTest::start(v.input_device.clone(), v.mic_threshold_db)),
            (false, true) => view.mic_test = None,
            _ => {}
        }
    }

    /// Mic level for the settings meter: (dBFS, loud enough, problem, from the call).
    pub fn mic_meter(&self) -> Option<(f32, bool, Option<String>, bool)> {
        if let Some(s) = self.voice.as_ref().and_then(|c| c.session.as_ref()) {
            return Some((s.mic_level_db(), s.mic_active(), None, true));
        }
        let t = self.settings.as_ref()?.mic_test.as_ref()?;
        Some((t.level_db(), t.voice_active(), t.problem(), false))
    }

    fn drain_notifications(&mut self) {
        let pending = self.client.store_mut().take_notifications();
        let cfg = &self.config.settings.notifications;
        if !cfg.enabled {
            return;
        }
        for mut n in pending {
            if !cfg.show_text {
                n.body = "New message".into();
            }
            // Skip what you're already looking at.
            if self.term_focused && self.open == Some(n.channel) {
                continue;
            }
            crate::notify::show(n);
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let order = [Focus::Guilds, Focus::Channels, Focus::Messages, Focus::Input];
        let i = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        let n = order.len();
        self.focus = order[if forward { (i + 1) % n } else { (i + n - 1) % n }];
    }

    fn on_guilds_key(&mut self, k: KeyEvent) {
        let count = self.client.store().guilds.len() + 1;
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => self.select_guild((self.guild_idx + 1).min(count - 1)),
            KeyCode::Char('k') | KeyCode::Up => self.select_guild(self.guild_idx.saturating_sub(1)),
            KeyCode::Char('g') | KeyCode::Home => self.select_guild(0),
            KeyCode::Char('G') | KeyCode::End => self.select_guild(count - 1),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                if let Some(g) = self.current_guild_id() {
                    self.subscribe(g);
                }
                self.focus = Focus::Channels;
            }
            _ => {}
        }
    }

    fn select_guild(&mut self, idx: usize) {
        if idx != self.guild_idx {
            self.guild_idx = idx;
            self.channel_idx = 0;
            self.channel_list = ListState::default();
            let first = self.entries().iter().position(|e| e.selectable()).unwrap_or(0);
            self.channel_idx = first;
        }
    }

    fn on_channels_key(&mut self, k: KeyEvent) {
        let entries = self.entries();
        let selectable: Vec<usize> =
            entries.iter().enumerate().filter(|(_, e)| e.selectable()).map(|(i, _)| i).collect();
        let pos = selectable.iter().position(|&i| i == self.channel_idx);
        match k.code {
            KeyCode::Char('j') | KeyCode::Down => {
                let next = pos.map_or(0, |p| (p + 1).min(selectable.len().saturating_sub(1)));
                if let Some(&i) = selectable.get(next) {
                    self.channel_idx = i;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                let prev = pos.map_or(0, |p| p.saturating_sub(1));
                if let Some(&i) = selectable.get(prev) {
                    self.channel_idx = i;
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                if let Some(&i) = selectable.first() {
                    self.channel_idx = i;
                }
            }
            KeyCode::Char('G') | KeyCode::End => {
                if let Some(&i) = selectable.last() {
                    self.channel_idx = i;
                }
            }
            KeyCode::Char('h') | KeyCode::Left => self.focus = Focus::Guilds,
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                if let Some(e) = entries.get(self.channel_idx).filter(|e| e.selectable()) {
                    match e.kind {
                        EntryKind::Forum => {
                            self.info("Forum and media channels aren't supported yet");
                            return;
                        }
                        EntryKind::Voice => {
                            if let Some(g) = self.current_guild_id() {
                                self.join_voice(g, e.id);
                            }
                        }
                        EntryKind::VoiceMember => {
                            // The voice channel is the nearest one above.
                            let channel = entries[..self.channel_idx]
                                .iter()
                                .rev()
                                .find(|x| x.kind == EntryKind::Voice)
                                .map(|x| x.id);
                            if let (Some(g), Some(ch)) = (self.current_guild_id(), channel) {
                                self.toggle_watch(g, ch, e.id, e.label.clone());
                            }
                            return;
                        }
                        _ => {}
                    }
                    self.open_channel(e.id);
                }
            }
            _ => {}
        }
    }

    fn on_messages_key(&mut self, k: KeyEvent) {
        let Some(ch) = self.open else {
            if matches!(k.code, KeyCode::Char('h') | KeyCode::Left) {
                self.focus = Focus::Channels;
            }
            return;
        };
        let (ids, me): (Vec<(Id, Id)>, Option<Id>) = {
            let st = self.client.store();
            let ids = st
                .messages
                .get(&ch)
                .map(|cm| cm.messages.iter().map(|m| (m.id, m.author.id)).collect())
                .unwrap_or_default();
            (ids, st.my_id())
        };
        let pos = self.msg_sel.and_then(|s| ids.iter().position(|(id, _)| *id == s));
        match k.code {
            KeyCode::Char('k') | KeyCode::Up => {
                let next = match pos {
                    None => ids.len().checked_sub(1),
                    Some(p) => Some(p.saturating_sub(1)),
                };
                if next == Some(0) {
                    self.want_history = true;
                }
                self.msg_sel = next.and_then(|i| ids.get(i)).map(|x| x.0);
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.msg_sel = match pos {
                    Some(p) if p + 1 < ids.len() => Some(ids[p + 1].0),
                    _ => None,
                };
                if self.msg_sel.is_none() {
                    self.scroll = 0;
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.msg_sel = ids.first().map(|x| x.0);
                self.want_history = true;
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.msg_sel = None;
                self.scroll = 0;
            }
            KeyCode::Esc => {
                self.msg_sel = None;
                self.scroll = 0;
            }
            KeyCode::Char('h') | KeyCode::Left => self.focus = Focus::Channels,
            KeyCode::Enter => self.focus = Focus::Input,
            KeyCode::Char('r') => {
                if let Some(sel) = self.msg_sel {
                    self.compose = Compose::Reply(sel);
                    self.focus = Focus::Input;
                }
            }
            KeyCode::Char('e') => {
                if let Some(p) = pos {
                    if Some(ids[p].1) == me {
                        self.start_edit(ch, ids[p].0);
                    } else {
                        self.info("You can only edit your own messages");
                    }
                }
            }
            KeyCode::Char('d') => {
                if let Some(p) = pos {
                    // Discord enforces permissions; deleting others' messages needs Manage Messages.
                    self.confirm_delete = Some((ch, ids[p].0));
                }
            }
            KeyCode::Char('o') => {
                if let Some(sel) = self.msg_sel {
                    self.open_link(ch, sel);
                }
            }
            _ => {}
        }
    }

    fn on_input_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        match k.code {
            KeyCode::Esc => {
                match self.compose {
                    Compose::Edit(_) => {
                        self.input.clear();
                        self.compose = Compose::New;
                    }
                    Compose::Reply(_) => self.compose = Compose::New,
                    Compose::New => {}
                }
                self.focus = Focus::Messages;
            }
            KeyCode::Enter if alt || k.modifiers.contains(KeyModifiers::SHIFT) => self.input.insert_char('\n'),
            KeyCode::Char('j') if ctrl => self.input.insert_char('\n'),
            KeyCode::Enter => self.submit(),
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Backspace if alt => self.input.delete_word(),
            KeyCode::Backspace => self.input.backspace(),
            KeyCode::Delete => self.input.delete(),
            KeyCode::Left => self.input.left(),
            KeyCode::Right => self.input.right(),
            KeyCode::Home => self.input.home(),
            KeyCode::End => self.input.end(),
            KeyCode::Char('a') if ctrl => self.input.home(),
            KeyCode::Char('e') if ctrl => self.input.end(),
            KeyCode::Char('w') if ctrl => self.input.delete_word(),
            KeyCode::Char('u') if ctrl => self.input.clear(),
            KeyCode::Up if self.input.is_empty() => self.edit_last_own(),
            KeyCode::Char(c) if !ctrl => {
                self.input.insert_char(c);
                self.maybe_send_typing();
            }
            _ => {}
        }
    }

    // ----------------------------------------------------------- actions

    fn current_guild_id(&self) -> Option<Id> {
        if self.guild_idx == 0 {
            return None;
        }
        self.client.store().guilds.get(self.guild_idx - 1).map(|g| g.id)
    }

    fn subscribe(&mut self, guild: Id) {
        if self.subscribed.insert(guild) {
            self.client.subscribe_guild(guild);
        }
    }

    fn open_channel(&mut self, id: Id) {
        if self.open != Some(id) {
            self.open = Some(id);
            self.msg_sel = None;
            self.scroll = 0;
            self.compose = Compose::New;
            self.confirm_delete = None;
            let (loaded, guild) = {
                let st = self.client.store();
                (st.messages.contains_key(&id), st.channels.get(&id).and_then(|c| c.guild_id))
            };
            if let Some(g) = guild {
                self.subscribe(g);
            }
            if !loaded {
                self.request_history(id);
            }
            self.schedule_ack();
        }
        self.focus = Focus::Input;
    }

    pub fn request_history(&mut self, ch: Id) {
        {
            let st = self.client.store();
            if st.messages.get(&ch).is_some_and(|cm| cm.reached_start) {
                return;
            }
        }
        if !self.loading.insert(ch) {
            return;
        }
        let c = self.client.clone();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let res = c.load_history(ch).await.map_err(|e| e.to_string());
            let _ = tx.send(AppMsg::History(ch, res));
        });
    }

    pub fn is_loading(&self, ch: Id) -> bool {
        self.loading.contains(&ch)
    }

    fn schedule_ack(&mut self) {
        if let Some(ch) = self.open {
            self.ack_due = Some((ch, Instant::now() + ACK_DELAY));
        }
    }

    fn maybe_send_typing(&mut self) {
        let Some(ch) = self.open else { return };
        if matches!(self.compose, Compose::Edit(_)) || self.input.text().starts_with('/') {
            return;
        }
        if self.last_typing.is_some_and(|(c, t)| c == ch && t.elapsed() < TYPING_EVERY) {
            return;
        }
        self.last_typing = Some((ch, Instant::now()));
        let c = self.client.clone();
        tokio::spawn(async move {
            if let Err(e) = c.typing(ch).await {
                tracing::debug!("typing failed: {e}");
            }
        });
    }

    fn submit(&mut self) {
        let text = self.input.text().trim_end().to_string();
        if text.trim().is_empty() {
            return;
        }
        let Some(ch) = self.open else {
            self.error("Open a channel first (select one and press Enter)");
            return;
        };
        let c = self.client.clone();
        let tx = self.tx.clone();
        match self.compose {
            Compose::Edit(id) => {
                tokio::spawn(async move {
                    if let Err(e) = c.edit_message(ch, id, text).await {
                        let _ = tx.send(AppMsg::Error(format!("Edit failed: {e}")));
                    }
                });
            }
            Compose::Reply(_) | Compose::New => {
                let reply = match self.compose {
                    Compose::Reply(id) => Some(id),
                    _ => None,
                };
                tokio::spawn(async move {
                    if let Err(e) = c.send_message(ch, text, reply).await {
                        let _ = tx.send(AppMsg::Error(format!("Send failed: {e}")));
                    }
                });
            }
        }
        self.input.clear();
        self.compose = Compose::New;
        self.msg_sel = None;
        self.scroll = 0;
        self.last_typing = None;
    }

    fn start_edit(&mut self, ch: Id, id: Id) {
        let content = self
            .client
            .store()
            .messages
            .get(&ch)
            .and_then(|cm| cm.messages.iter().find(|m| m.id == id))
            .map(|m| m.content.clone());
        if let Some(c) = content {
            self.input.set(&c);
            self.compose = Compose::Edit(id);
            self.msg_sel = Some(id);
            self.focus = Focus::Input;
        }
    }

    fn edit_last_own(&mut self) {
        let Some(ch) = self.open else { return };
        let last = {
            let st = self.client.store();
            let me = st.my_id();
            st.messages
                .get(&ch)
                .and_then(|cm| cm.messages.iter().rev().find(|m| Some(m.author.id) == me && matches!(m.kind, 0 | 19)))
                .map(|m| m.id)
        };
        if let Some(id) = last {
            self.start_edit(ch, id);
        }
    }

    fn open_link(&mut self, ch: Id, id: Id) {
        let url = {
            let st = self.client.store();
            st.messages.get(&ch).and_then(|cm| cm.messages.iter().find(|m| m.id == id)).and_then(|m| {
                m.attachments.first().map(|a| a.url.clone()).or_else(|| {
                    m.content
                        .split_whitespace()
                        .find(|w| w.starts_with("https://") || w.starts_with("http://"))
                        .map(|w| w.trim_matches(|c| c == '<' || c == '>').to_string())
                })
            })
        };
        match url {
            Some(u) => {
                let spawned = std::process::Command::new("xdg-open")
                    .arg(&u)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                match spawned {
                    Ok(_) => self.info(format!("Opened {u}")),
                    Err(e) => self.error(format!("Could not run xdg-open: {e}")),
                }
            }
            None => self.info("No link or attachment in this message"),
        }
    }

    fn scroll_by(&mut self, delta: isize) {
        self.msg_sel = None;
        self.scroll = if delta >= 0 {
            self.scroll.saturating_add(delta as usize)
        } else {
            self.scroll.saturating_sub(delta.unsigned_abs())
        };
    }

    // ----------------------------------------------------------- lists

    /// Entries for the channel pane (DM list or the selected guild's channels).
    pub fn entries(&self) -> Vec<Entry> {
        let st = self.client.store();
        entries_for(&st, self.guild_idx, self.voice.as_ref())
    }

    // ------------------------------------------------------------ voice

    /// Tells Discord which voice channel we're in and our mute/deafen state.
    fn send_voice_state(&self) {
        if let Some(c) = &self.voice {
            let muted = self.voice_muted || self.voice_deaf;
            self.client.update_voice_state(Some(c.guild), Some(c.channel), muted, self.voice_deaf);
        }
    }

    fn join_voice(&mut self, guild: Id, channel: Id) {
        if self.voice.as_ref().is_some_and(|c| c.guild == guild && c.channel == channel) {
            return;
        }
        let fresh = self.voice.is_none();
        if fresh && self.config.settings.voice.join_muted && !self.voice_deaf {
            self.voice_muted = true;
        }
        // Switching channels: drop the old connection first.
        self.voice = Some(VoiceCall::new(guild, channel));
        self.send_voice_state();
        self.info(if self.voice_muted || self.voice_deaf {
            "Joining voice (muted; press m to talk)…"
        } else {
            "Joining voice…"
        });
    }

    pub fn leave_voice(&mut self) {
        self.stop_watching();
        self.stop_stream();
        if let Some(call) = self.voice.take() {
            self.client.update_voice_state(Some(call.guild), None, self.voice_muted, self.voice_deaf);
        }
    }

    fn toggle_mute(&mut self) {
        if self.voice_deaf {
            // Undeafening also unmutes, as in the official client.
            self.voice_deaf = false;
            self.voice_muted = false;
        } else {
            self.voice_muted = !self.voice_muted;
        }
        self.apply_voice_flags();
        self.info(if self.voice_muted { "Microphone muted" } else { "Microphone on" });
    }

    fn toggle_deaf(&mut self) {
        self.voice_deaf = !self.voice_deaf;
        self.apply_voice_flags();
        self.info(if self.voice_deaf { "Deafened" } else { "Undeafened" });
    }

    fn apply_voice_flags(&self) {
        if let Some(s) = self.voice.as_ref().and_then(|c| c.session.as_ref()) {
            s.set_mute(self.voice_muted || self.voice_deaf);
            s.set_deaf(self.voice_deaf);
        }
        self.send_voice_state();
    }

    // ----------------------------------------------------------- Go Live

    fn toggle_stream(&mut self) {
        if self.stream.is_some() {
            self.stop_stream();
            self.info("Stopped streaming");
            return;
        }
        if self.picking_screen {
            self.info("Pick a screen or window in the dialog (or cancel it)");
            return;
        }
        if !self.voice.as_ref().is_some_and(|c| c.phase == VoicePhase::Connected) {
            self.error("Join a voice channel first (and wait until it says connected)");
            return;
        }
        match self.config.settings.stream.audio.as_str() {
            "none" => self.start_share(AudioChoice::None),
            "desktop" => self.start_share(AudioChoice::Desktop),
            _ => self.open_audio_picker(),
        }
    }

    fn test_source() -> bool {
        std::env::var("CHINWAG_STREAM_SOURCE").as_deref() == Ok("test")
    }

    fn open_audio_picker(&mut self) {
        let mut items = vec![
            (AudioChoice::None, "no sound".to_string()),
            (AudioChoice::Desktop, "everything you hear, except this call".to_string()),
        ];
        if Self::test_source() {
            items.push((AudioChoice::Tone, "beeps, for testing".to_string()));
        }
        if let AudioChoice::App(name) = &self.last_audio {
            items.push((self.last_audio.clone(), format!("{name} (not playing right now?)")));
        }
        let selected = items.iter().position(|(c, _)| *c == self.last_audio).unwrap_or(0);
        self.audio_picker = Some(AudioPicker { items, selected, loading: true, error: None });
        let tx = self.tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(AppMsg::AudioApps(chinwag_stream::list_audio_apps()));
        });
    }

    fn on_audio_apps(&mut self, res: Result<Vec<AudioApp>, String>) {
        let Some(p) = self.audio_picker.as_mut() else { return };
        p.loading = false;
        match res {
            Ok(apps) => {
                let current = p.items.get(p.selected).map(|(c, _)| c.clone());
                // Replace a remembered app with the live entry, if it's playing.
                p.items.retain(|(c, _)| !matches!(c, AudioChoice::App(_)));
                for app in apps {
                    let detail = if app.streams > 1 {
                        format!("only this app's sound ({} streams)", app.streams)
                    } else {
                        "only this app's sound".to_string()
                    };
                    p.items.push((AudioChoice::App(app.name), detail));
                }
                if let Some(AudioChoice::App(name)) = &current
                    && !p.items.iter().any(|(c, _)| Some(c) == current.as_ref())
                {
                    p.items.push((AudioChoice::App(name.clone()), format!("{name} (not playing right now)")));
                }
                p.selected = current.and_then(|c| p.items.iter().position(|(x, _)| *x == c)).unwrap_or(0);
            }
            Err(e) => p.error = Some(format!("Can't list apps: {e}")),
        }
    }

    fn on_audio_picker_key(&mut self, k: KeyEvent) {
        let Some(p) = self.audio_picker.as_mut() else { return };
        let n = p.items.len().max(1);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.audio_picker = None;
                self.info("Screen sharing cancelled");
            }
            KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => p.selected = (p.selected + n - 1) % n,
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => p.selected = (p.selected + 1) % n,
            KeyCode::Enter | KeyCode::Char(' ') => {
                let choice = p.items.get(p.selected).map(|(c, _)| c.clone()).unwrap_or(AudioChoice::None);
                self.audio_picker = None;
                self.last_audio = choice.clone();
                self.start_share(choice);
            }
            _ => {}
        }
    }

    /// Starts sharing: the test pattern, or the desktop's screen picker.
    fn start_share(&mut self, audio: AudioChoice) {
        if !self.voice.as_ref().is_some_and(|c| c.phase == VoicePhase::Connected) {
            self.error("You left voice before the screen share started");
            return;
        }
        self.share_audio = audio;
        if Self::test_source() {
            let settings = StreamSettings::default();
            self.begin_stream(Box::new(TestPattern::new(settings.max_width, settings.max_height)), "test pattern");
            return;
        }
        // Ask the desktop which screen or window to share.
        self.picking_screen = true;
        self.info("Choose a screen or window to share…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(AppMsg::Capture(ScreenCapture::open().await));
        });
    }

    fn toggle_stream_pause(&mut self) {
        let Some(s) = self.stream.as_mut() else { return };
        s.paused = !s.paused;
        let paused = s.paused;
        if let Some(session) = &s.session {
            session.set_paused(paused);
        }
        self.client.set_stream_paused(&s.key, paused);
        self.info(if paused { "Stream paused" } else { "Stream resumed" });
    }

    fn on_capture(&mut self, res: Result<ScreenCapture, CaptureError>) {
        self.picking_screen = false;
        match res {
            Ok(capture) => {
                if self.voice.as_ref().is_some_and(|c| c.phase == VoicePhase::Connected) {
                    self.begin_stream(Box::new(capture), "screen");
                } else {
                    self.error("You left voice before the screen share started");
                }
            }
            Err(CaptureError::Cancelled) => self.info("Screen sharing cancelled"),
            Err(e) => self.error(e.to_string()),
        }
    }

    /// Opens the chosen sound source. Failing that, the picture goes alone.
    fn open_audio(&mut self, choice: &AudioChoice) -> Option<Box<dyn AudioSource>> {
        let target = match choice {
            AudioChoice::None => return None,
            AudioChoice::Tone => return Some(Box::new(TestTone::new())),
            AudioChoice::Desktop => AudioTarget::Desktop,
            AudioChoice::App(name) => AudioTarget::App(name.clone()),
        };
        match AudioCapture::start(target) {
            Ok(c) => Some(Box::new(c)),
            Err(e) => {
                self.error(format!("Sharing without sound: {e}"));
                None
            }
        }
    }

    fn begin_stream(&mut self, source: Box<dyn FrameSource>, source_name: &'static str) {
        let Some((guild, channel)) = self.voice.as_ref().map(|c| (c.guild, c.channel)) else { return };
        let Some(me) = self.client.store().my_id() else { return };
        let choice = std::mem::replace(&mut self.share_audio, AudioChoice::None);
        let audio = self.open_audio(&choice);
        let audio_name = audio.as_ref().and_then(|_| choice.short());
        let key = Client::stream_key(guild, channel, me);
        self.client.create_stream(guild, channel, &key);
        self.stream = Some(GoLive {
            key,
            phase: StreamPhase::Requested,
            paused: false,
            viewers: 0,
            source_name,
            audio_name,
            audio,
            rtc_server_id: None,
            server: None,
            session: None,
            source: Some(source),
            seq: 0,
        });
        self.info(format!("Starting stream ({source_name})…"));
    }

    pub fn stop_stream(&mut self) {
        if let Some(s) = self.stream.take() {
            self.client.delete_stream(&s.key);
            if let Some(session) = &s.session {
                session.stop();
            }
        }
    }

    fn on_stream(&mut self, st: GoLiveStream) {
        if let Some(w) = self.watching.as_mut().filter(|w| w.key == st.stream_key) {
            if st.rtc_server_id.is_some() {
                w.rtc_server_id = st.rtc_server_id;
            }
            w.paused = st.paused;
            return self.watch_try_start();
        }
        let Some(s) = self.stream.as_mut().filter(|s| s.key == st.stream_key) else { return };
        if st.rtc_server_id.is_some() {
            s.rtc_server_id = st.rtc_server_id;
        }
        s.viewers = st.viewer_ids.len();
        self.stream_try_start();
    }

    fn on_stream_server(&mut self, ss: StreamServer) {
        if let Some(w) = self.watching.as_mut().filter(|w| w.key == ss.stream_key) {
            if w.viewer.is_some() {
                // Moved to another server: reconnect.
                w.viewer = None;
                w.window = None;
                w.phase = WatchPhase::Requested;
            }
            w.server = ss.endpoint.map(|e| (e, ss.token));
            return self.watch_try_start();
        }
        let Some(s) = self.stream.as_mut().filter(|s| s.key == ss.stream_key) else { return };
        if s.session.is_some() {
            // The picture source already went to the old connection.
            self.stop_stream();
            self.error("Discord moved the stream to another server; press S to start again");
            return;
        }
        s.server = ss.endpoint.map(|e| (e, ss.token));
        self.stream_try_start();
    }

    fn on_stream_delete(&mut self, sd: StreamDelete) {
        if self.watching.as_ref().is_some_and(|w| w.key == sd.stream_key) {
            let name = self.watching.take().map(|w| w.name).unwrap_or_default();
            match sd.reason.as_deref() {
                Some("user_requested") => {}
                Some("stream_full") => self.error(format!("{name}'s stream is full")),
                Some(reason) => self.error(format!("{name}'s stream ended ({})", reason.replace('_', " "))),
                None => self.info(format!("{name}'s stream ended")),
            }
            return;
        }
        if self.stream.as_ref().is_none_or(|s| s.key != sd.stream_key) {
            return;
        }
        self.stream = None;
        match sd.reason.as_deref() {
            Some("user_requested") | None => {}
            Some(reason) => self.error(format!("Stream ended: {}", reason.replace('_', " "))),
        }
    }

    fn stream_try_start(&mut self) {
        let (me, session_id) = {
            let st = self.client.store();
            (st.my_id(), st.session_id.clone())
        };
        let user_agent = self.client.http().props().user_agent.clone();
        let Some(s) = self.stream.as_mut() else { return };
        if s.session.is_some() || s.source.is_none() {
            return;
        }
        let (Some(rtc), Some((endpoint, token)), Some(me), Some(session_id)) =
            (s.rtc_server_id, s.server.clone(), me, session_id)
        else {
            return;
        };
        self.voice_seq += 1;
        s.seq = self.voice_seq;
        let seq = s.seq;
        let info = StreamInfo { rtc_server_id: rtc.0, user_id: me.0, session_id, endpoint, token, user_agent };
        let settings = StreamSettings::from_quality(&self.config.settings.stream.quality).unwrap_or_default();
        let Some(source) = s.source.take() else { return };
        let (session, mut rx) = StreamSession::start(info, settings, source, s.audio.take());
        s.session = Some(session);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if tx.send(AppMsg::Stream(seq, ev)).is_err() {
                    break;
                }
            }
        });
    }

    fn on_stream_event(&mut self, seq: u64, ev: StreamEvent) {
        let Some(s) = self.stream.as_mut().filter(|s| s.seq == seq) else { return };
        match ev {
            StreamEvent::Connected { width, height } => {
                s.phase = StreamPhase::Starting;
                tracing::info!(width, height, "stream connected");
            }
            StreamEvent::Live => {
                s.phase = StreamPhase::Live;
                let msg = format!("You're live ({})", s.source_name);
                self.info(msg);
            }
            StreamEvent::SourceEnded => {
                self.stop_stream();
                self.info("Screen sharing stopped");
            }
            StreamEvent::AudioProblem(p) => self.error(p),
            StreamEvent::Ended => {}
            StreamEvent::Failed(e) => {
                self.stop_stream();
                self.error(format!("Stream failed: {e}"));
            }
        }
    }

    // ---------------------------------------------------------- watching

    fn toggle_watch(&mut self, guild: Id, channel: Id, user: Id, name: String) {
        if self.watching.as_ref().is_some_and(|w| w.user == user) {
            self.stop_watching();
            self.info("Stopped watching");
            return;
        }
        if self.client.store().my_id() == Some(user) {
            self.info("That's your own stream");
            return;
        }
        if !self.voice.as_ref().is_some_and(|c| c.channel == channel && c.phase == VoicePhase::Connected) {
            self.error("Join this voice channel first to watch streams in it");
            return;
        }
        self.stop_watching();
        let key = Client::stream_key(guild, channel, user);
        self.client.watch_stream(&key);
        self.info(format!("Joining {name}'s stream…"));
        let inline = matches!(self.config.settings.stream.watch_in.as_str(), "terminal" | "both");
        self.watching = Some(Watching {
            key,
            user,
            name,
            phase: WatchPhase::Requested,
            size: None,
            paused: false,
            inline,
            rtc_server_id: None,
            server: None,
            viewer: None,
            window: None,
            seq: 0,
        });
    }

    pub fn stop_watching(&mut self) {
        if let Some(w) = self.watching.take() {
            self.client.delete_stream(&w.key);
        }
    }

    fn watch_try_start(&mut self) {
        let (me, session_id) = {
            let st = self.client.store();
            (st.my_id(), st.session_id.clone())
        };
        let user_agent = self.client.http().props().user_agent.clone();
        let tx = self.tx.clone();
        let Some(w) = self.watching.as_mut() else { return };
        if w.viewer.is_some() {
            return;
        }
        let (Some(rtc), Some((endpoint, token)), Some(me), Some(session_id)) =
            (w.rtc_server_id, w.server.clone(), me, session_id)
        else {
            return;
        };
        self.voice_seq += 1;
        w.seq = self.voice_seq;
        let seq = w.seq;
        let info = StreamInfo { rtc_server_id: rtc.0, user_id: me.0, session_id, endpoint, token, user_agent };
        let sound = self.stream_sound.clone();
        let audio: chinwag_stream::watch::AudioOut = Box::new(move |pcm: &[f32]| {
            if let Some(out) = sound.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                out.push(pcm);
            }
        });
        let (viewer, mut rx) = StreamViewer::start(info, w.user.0, Some(audio));
        let closed = tx.clone();
        let want_window = self.config.settings.stream.watch_in != "terminal";
        let opened = if want_window {
            crate::video_window::VideoWindow::open(format!("{} · chinwag", w.name), viewer.frames(), move || {
                let _ = closed.send(AppMsg::WatchWindowClosed(seq));
            })
            .map(Some)
        } else {
            Ok(None)
        };
        w.viewer = Some(viewer);
        w.phase = WatchPhase::Connecting;
        let failed = match opened {
            Ok(win) => {
                w.window = win;
                None
            }
            Err(e) => {
                // No window: show it here instead.
                w.inline = true;
                Some(e)
            }
        };
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                if tx.send(AppMsg::Watch(seq, ev)).is_err() {
                    break;
                }
            }
        });
        if let Some(e) = failed {
            self.error(format!("Can't open a window ({e}); showing the stream here"));
        }
    }

    /// Pictures of the stream being watched, once connected.
    pub fn watch_frames(&self) -> Option<std::sync::Arc<chinwag_stream::FrameSlot>> {
        self.watching.as_ref()?.viewer.as_ref().map(|v| v.frames())
    }

    /// Whether the chat pane shows the stream being watched.
    pub fn inline_video(&self) -> bool {
        self.watching.as_ref().is_some_and(|w| w.inline)
    }

    /// Draws (or removes) the kitty-graphics picture after a screen update.
    fn flush_kitty(&mut self) {
        if crate::graphics::mode() != crate::graphics::Graphics::Kitty {
            return;
        }
        let slot = self.watch_frames();
        let frame = slot.as_ref().and_then(|s| s.latest());
        let counter = slot.as_ref().map_or(0, |s| s.counter());
        let area = self.kitty_area;
        if let Err(e) = self.kitty.update(&mut std::io::stdout(), area, frame.as_deref(), counter) {
            tracing::debug!("kitty picture failed: {e}");
        }
    }

    fn on_watch_event(&mut self, seq: u64, ev: WatchEvent) {
        let Some(w) = self.watching.as_mut().filter(|w| w.seq == seq) else { return };
        match ev {
            WatchEvent::Connected => tracing::info!("watching: connected"),
            WatchEvent::Video { width, height } => {
                w.size = Some((width, height));
                if w.phase != WatchPhase::Watching {
                    w.phase = WatchPhase::Watching;
                    let msg = format!("Watching {} ({width}×{height}); W to stop", w.name);
                    self.info(msg);
                }
            }
            WatchEvent::Paused(p) => w.paused = p,
            WatchEvent::Ended => {}
            WatchEvent::Failed(e) => {
                let name = w.name.clone();
                self.stop_watching();
                self.error(format!("Watching {name} failed: {e}"));
            }
        }
    }

    /// Someone in the call is talking but their audio doesn't arrive.
    fn on_voice_stall(&mut self, user: Id) {
        let name = {
            let st = self.client.store();
            st.users.get(&user).map(|u| u.global_name.clone().unwrap_or_else(|| u.username.clone()))
        }
        .unwrap_or_else(|| "someone".into());
        if !self.config.settings.voice.auto_rejoin {
            self.error(format!(
                "No audio is arriving from {name}; the call may be stuck. Leave (X) and rejoin to fix it."
            ));
            return;
        }
        if self.stream.is_some() {
            self.error(format!(
                "No audio is arriving from {name}. Not rejoining while you stream; leave (X) and rejoin to fix it."
            ));
            return;
        }
        self.rejoins.retain(|t| t.elapsed() < REJOIN_WINDOW);
        if self.rejoins.len() >= MAX_REJOINS {
            self.error(format!("Still no audio from {name} after {MAX_REJOINS} rejoins; giving up for now."));
            return;
        }
        self.rejoins.push(Instant::now());
        self.rejoin_voice();
        self.info(format!("No audio was arriving from {name}; rejoining voice…"));
    }

    /// Leaves the current voice channel and joins it again.
    fn rejoin_voice(&mut self) {
        let Some((guild, channel)) = self.voice.as_ref().map(|c| (c.guild, c.channel)) else { return };
        tracing::info!(%channel, "rejoining voice");
        // Dropping the old call closes its connection.
        self.voice = Some(VoiceCall::new(guild, channel));
        self.client.update_voice_state(Some(guild), None, self.voice_muted || self.voice_deaf, self.voice_deaf);
        let tx = self.tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(REJOIN_PAUSE).await;
            let _ = tx.send(AppMsg::Rejoin(guild, channel));
        });
    }

    fn finish_rejoin(&mut self, guild: Id, channel: Id) {
        // Only if nothing changed in the meantime (e.g. you pressed X).
        if self.voice.as_ref().is_some_and(|c| {
            c.guild == guild && c.channel == channel && c.phase == VoicePhase::Joining && c.server.is_none()
        }) {
            self.send_voice_state();
        }
    }

    fn on_voice_server(&mut self, vs: VoiceServer) {
        let Some(call) = self.voice.as_mut() else { return };
        if vs.guild_id != Some(call.guild) {
            return;
        }
        // A new server (or none, while Discord moves the call) replaces the
        // current connection.
        call.session = None;
        call.connecting = false;
        call.phase = VoicePhase::Joining;
        call.server = Some(vs);
        self.voice_try_connect();
    }

    fn on_voice_state(&mut self, guild: Id) {
        let Some(call) = self.voice.as_ref() else { return };
        if call.guild != guild {
            return;
        }
        let mine = self.client.store().my_voice().and_then(|v| v.channel_id);
        match mine {
            Some(ch) => {
                if let Some(call) = self.voice.as_mut() {
                    call.channel = ch; // a moderator may have moved us
                }
                self.voice_try_connect();
            }
            None if call.phase != VoicePhase::Joining => {
                self.voice = None;
                self.error("You were disconnected from voice");
            }
            None => {}
        }
    }

    fn voice_try_connect(&mut self) {
        let (me, session_id, in_voice) = {
            let st = self.client.store();
            (st.my_id(), st.session_id.clone(), st.my_voice().and_then(|v| v.channel_id))
        };
        let Some(call) = self.voice.as_mut() else { return };
        if call.session.is_some() || call.connecting {
            return;
        }
        let Some(server) = call.server.clone() else { return };
        let Some(endpoint) = server.endpoint else { return };
        let (Some(me), Some(session_id), Some(channel)) = (me, session_id, in_voice) else { return };
        call.channel = channel;
        call.connecting = true;
        call.phase = VoicePhase::Connecting;
        self.voice_seq += 1;
        call.seq = self.voice_seq;
        let seq = call.seq;
        let info = ConnectInfo {
            server_id: call.guild.0,
            channel_id: channel.0,
            user_id: me.0,
            session_id,
            endpoint,
            token: server.token,
        };
        let settings = VoiceSettings {
            threshold_db: self.config.settings.voice.mic_threshold_db,
            muted: self.voice_muted || self.voice_deaf,
            deaf: self.voice_deaf,
            devices: self.device_choice(),
            // Off: the speaking flag can't tell quiet people from a stalled
            // call, which caused rejoin loops. Needs packet-level evidence.
            detect_stalls: false,
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            match VoiceSession::connect(info, settings).await {
                Ok((session, mut rx)) => {
                    let _ = tx.send(AppMsg::VoiceReady(seq, Ok(session)));
                    while let Some(ev) = rx.recv().await {
                        if tx.send(AppMsg::Voice(seq, ev)).is_err() {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(AppMsg::VoiceReady(seq, Err(e.to_string())));
                }
            }
        });
    }

    fn on_voice_ready(&mut self, seq: u64, res: Result<VoiceSession, String>) {
        let (muted, deaf) = (self.voice_muted || self.voice_deaf, self.voice_deaf);
        let Some(call) = self.voice.as_mut().filter(|c| c.seq == seq) else { return };
        call.connecting = false;
        match res {
            Ok(session) => {
                session.set_mute(muted);
                session.set_deaf(deaf);
                *self.stream_sound.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.stream_audio_out());
                call.session = Some(session);
                call.phase = VoicePhase::Connected;
                // The call's own meter replaces the settings' mic test.
                self.update_mic_test();
            }
            Err(e) => {
                tracing::warn!("voice connect failed: {e}");
                self.leave_voice();
                self.error(format!("Voice: {e}"));
            }
        }
    }

    fn on_voice_event(&mut self, seq: u64, ev: VoiceEvent) {
        let Some(call) = self.voice.as_mut().filter(|c| c.seq == seq) else { return };
        match ev {
            VoiceEvent::Connected => call.phase = VoicePhase::Connected,
            VoiceEvent::Speaking { user_id, speaking } => {
                if speaking {
                    call.speaking.insert(Id(user_id));
                } else {
                    call.speaking.remove(&Id(user_id));
                }
            }
            VoiceEvent::SelfSpeaking(on) => call.self_speaking = on,
            VoiceEvent::AudioProblem(p) => self.error(p),
            VoiceEvent::Stalled { user_id } => self.on_voice_stall(Id(user_id)),
            VoiceEvent::Disconnected(reason) => {
                self.leave_voice();
                self.update_mic_test();
                self.error(format!("Voice connection lost ({reason}). Press Enter on the channel to rejoin."));
            }
        }
    }
}

/// Shows a path with the home directory as `~`.
pub fn display_path(p: &std::path::Path) -> String {
    match dirs::home_dir().and_then(|h| p.strip_prefix(h).ok().map(|r| r.to_path_buf())) {
        Some(rest) => format!("~/{}", rest.display()),
        None => p.display().to_string(),
    }
}

pub fn entries_for(st: &Store, guild_idx: usize, call: Option<&VoiceCall>) -> Vec<Entry> {
    if guild_idx == 0 {
        return st
            .private_channels
            .iter()
            .filter_map(|id| st.channels.get(id))
            .map(|c| Entry {
                id: c.id,
                label: st.channel_name(c),
                kind: EntryKind::Dm,
                unread: st.mention_count(c.id) > 0 || st.is_unread(c.id),
                mentions: st.mention_count(c.id),
                muted: st.is_channel_muted(c.id),
                deaf: false,
                speaking: false,
                live: false,
            })
            .collect();
    }
    let Some(g) = st.guilds.get(guild_idx - 1) else { return Vec::new() };
    let me = st.my_id();
    let mut out = Vec::new();
    for c in st.visible_channels(g) {
        let kind = match c.kind {
            channel_type::GUILD_CATEGORY => EntryKind::Category,
            channel_type::GUILD_FORUM | channel_type::GUILD_MEDIA | channel_type::GUILD_DIRECTORY => EntryKind::Forum,
            _ if c.is_voice() => EntryKind::Voice,
            _ => EntryKind::Text,
        };
        out.push(Entry {
            id: c.id,
            label: st.channel_name(c),
            kind,
            unread: kind == EntryKind::Text && st.is_unread(c.id),
            mentions: st.mention_count(c.id),
            muted: st.is_channel_muted(c.id),
            deaf: false,
            speaking: false,
            live: false,
        });
        if kind == EntryKind::Voice {
            let in_call = call.filter(|v| v.channel == c.id);
            for vs in st.voice_members(g.id, c.id) {
                let speaking = in_call
                    .is_some_and(|v| v.speaking.contains(&vs.user_id) || (Some(vs.user_id) == me && v.self_speaking));
                out.push(Entry {
                    id: vs.user_id,
                    label: st.voice_name(vs),
                    kind: EntryKind::VoiceMember,
                    unread: false,
                    mentions: 0,
                    muted: vs.self_mute || vs.mute,
                    deaf: vs.self_deaf || vs.deaf,
                    speaking,
                    live: vs.self_stream,
                });
            }
        }
    }
    out
}

/// Quick switcher results. A leading `@`, `#` or `*` limits the search to
/// DMs, channels or servers. With no query, unread and recent places come first.
pub fn switch_results(st: &Store, query: &str) -> Vec<SwitchItem> {
    let (only, q) = match query.chars().next() {
        Some('@') => (Some(SwitchKind::Dm), &query[1..]),
        Some('#') => (Some(SwitchKind::Text), &query[1..]),
        Some('*') => (Some(SwitchKind::Server), &query[1..]),
        _ => (None, query),
    };
    // (item, recency) pairs
    let mut cands: Vec<(SwitchItem, Id)> = Vec::new();
    for id in &st.private_channels {
        let Some(c) = st.channels.get(id) else { continue };
        let detail = if c.kind == channel_type::GROUP_DM { "Group DM" } else { "Direct message" };
        cands.push((
            SwitchItem {
                kind: SwitchKind::Dm,
                id: c.id,
                guild: None,
                label: st.channel_name(c),
                detail: detail.into(),
                unread: st.mention_count(c.id) > 0 || st.is_unread(c.id),
                mentions: st.mention_count(c.id),
            },
            c.last_message_id.unwrap_or(c.id),
        ));
    }
    for g in st.guilds.iter().filter(|g| !g.unavailable) {
        let (g_unread, g_mentions) = st.guild_unread(g);
        cands.push((
            SwitchItem {
                kind: SwitchKind::Server,
                id: g.id,
                guild: Some(g.id),
                label: g.name.clone(),
                detail: "Server".into(),
                unread: g_unread && !st.is_guild_muted(g.id),
                mentions: g_mentions,
            },
            Id(0),
        ));
        for c in st.visible_channels(g) {
            let kind = match c.kind {
                channel_type::GUILD_CATEGORY | channel_type::GUILD_FORUM | channel_type::GUILD_MEDIA => continue,
                channel_type::GUILD_DIRECTORY => continue,
                _ if c.is_voice() => SwitchKind::Voice,
                _ => SwitchKind::Text,
            };
            let muted = st.is_guild_muted(g.id) || st.is_channel_muted(c.id);
            cands.push((
                SwitchItem {
                    kind,
                    id: c.id,
                    guild: Some(g.id),
                    label: st.channel_name(c),
                    detail: g.name.clone(),
                    unread: kind == SwitchKind::Text && !muted && st.is_unread(c.id),
                    mentions: st.mention_count(c.id),
                },
                c.last_message_id.unwrap_or(Id(0)),
            ));
        }
    }
    cands.retain(|(it, _)| match only {
        None => true,
        Some(SwitchKind::Text) => matches!(it.kind, SwitchKind::Text | SwitchKind::Voice),
        Some(k) => it.kind == k,
    });

    let q = q.trim();
    let mut scored: Vec<(i64, Id, SwitchItem)> = if q.is_empty() {
        cands
            .into_iter()
            .filter(|(it, _)| it.kind != SwitchKind::Server || only == Some(SwitchKind::Server))
            .map(|(it, rec)| {
                let rank = i64::from(it.mentions > 0) * 2 + i64::from(it.unread);
                (rank, rec, it)
            })
            .collect()
    } else {
        cands
            .into_iter()
            .filter_map(|(it, rec)| {
                let s = crate::fuzzy::score(q, &it.label)
                    .or_else(|| crate::fuzzy::score(q, &format!("{} {}", it.detail, it.label)).map(|s| s - 25))?;
                Some((s, rec, it))
            })
            .collect()
    };
    // Ties: text channels and DMs before voice channels before servers.
    let kind_rank = |k: SwitchKind| match k {
        SwitchKind::Text | SwitchKind::Dm => 2,
        SwitchKind::Voice => 1,
        SwitchKind::Server => 0,
    };
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(kind_rank(b.2.kind).cmp(&kind_rank(a.2.kind))).then(b.1.cmp(&a.1)));
    scored.into_iter().take(SWITCH_LIMIT).map(|(_, _, it)| it).collect()
}

#[cfg(test)]
mod switcher_tests {
    use super::*;
    use chinwag_core::model::Ready;

    const READY: &str = include_str!("../../chinwag-core/tests/fixtures/ready.json");

    fn store() -> Store {
        let mut st = Store::default();
        let ready: Ready = serde_json::from_str(READY).unwrap();
        st.load_ready(ready);
        st
    }

    #[test]
    fn empty_query_puts_mentions_first_and_hides_servers() {
        let st = store();
        let r = switch_results(&st, "");
        // #general has an unread mention in the fixture.
        assert_eq!(r[0].label, "general");
        assert_eq!(r[0].mentions, 1);
        assert!(r.iter().all(|i| i.kind != SwitchKind::Server));
        assert!(r.iter().all(|i| i.label != "secret"), "hidden channels never show up");
    }

    #[test]
    fn fuzzy_search_and_prefix_filters() {
        let st = store();
        assert_eq!(switch_results(&st, "rul")[0].label, "rules");
        assert_eq!(switch_results(&st, "gnrl")[0].label, "general");
        // A voice channel with the same name never outranks the text channel.
        let mut st = st;
        st.channels.get_mut(&Id(3003)).unwrap().name = Some("General".into());
        let r = switch_results(&st, "gen");
        assert_eq!((r[0].label.as_str(), r[0].kind), ("general", SwitchKind::Text));
        assert_eq!(r[1].kind, SwitchKind::Voice);
        let dms = switch_results(&st, "@");
        assert!(!dms.is_empty() && dms.iter().all(|i| i.kind == SwitchKind::Dm));
        let servers = switch_results(&st, "*test");
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].kind, SwitchKind::Server);
        // Matching on the server name too: "test gen" finds #general.
        assert!(switch_results(&st, "test gen").iter().any(|i| i.label == "general"));
        assert!(switch_results(&st, "zzzz").is_empty());
    }
}
