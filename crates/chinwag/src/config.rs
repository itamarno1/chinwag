//! The settings file, `~/.config/chinwag/config.toml`.
//!
//! The file is optional; missing keys use the defaults. The settings screen
//! edits it in place (comments and unknown keys are kept). A few environment
//! variables override it for one run (see `ENV_OVERRIDES`).

use serde::Deserialize;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table, value};

/// Points chinwag at another config file.
pub const ENV_CONFIG: &str = "CHINWAG_CONFIG";

/// Lowest and highest mic sensitivity the settings allow (dBFS).
pub const THRESHOLD_RANGE: (f32, f32) = (-90.0, -10.0);

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub voice: VoiceConfig,
    pub stream: StreamConfig,
    pub notifications: NotificationConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    /// Microphone level (dBFS) that opens the voice gate.
    pub mic_threshold_db: f32,
    /// Microphone device ID or name; `None` = system default.
    pub input_device: Option<String>,
    /// Speaker device ID or name; `None` = system default.
    pub output_device: Option<String>,
    /// Start muted when joining a voice channel.
    pub join_muted: bool,
    /// Leave and rejoin when someone is talking but no audio arrives.
    pub auto_rejoin: bool,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct StreamConfig {
    /// Screen share quality, e.g. `720p30`.
    pub quality: String,
    /// Audio to share with the screen: `ask`, `none` or `desktop`.
    pub audio: String,
    /// Where watched streams show: `window`, `terminal` or `both`.
    pub watch_in: String,
}

/// Values for `stream.watch_in`.
pub const WATCH_IN: [&str; 3] = ["window", "terminal", "both"];

/// Values for `stream.audio`.
pub const STREAM_AUDIO: [&str; 3] = ["ask", "none", "desktop"];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct NotificationConfig {
    pub enabled: bool,
    /// Include the message text (otherwise just who and where).
    pub show_text: bool,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            mic_threshold_db: chinwag_voice::DEFAULT_THRESHOLD_DB,
            input_device: None,
            output_device: None,
            join_muted: false,
            auto_rejoin: true,
        }
    }
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self { quality: "720p30".into(), audio: "ask".into(), watch_in: "window".into() }
    }
}

impl Default for NotificationConfig {
    fn default() -> Self {
        Self { enabled: true, show_text: true }
    }
}

/// Settings keys, as `section.key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    MicThreshold,
    InputDevice,
    OutputDevice,
    JoinMuted,
    AutoRejoin,
    StreamQuality,
    StreamAudio,
    WatchIn,
    Notifications,
    NotificationText,
}

impl Key {
    /// Settings shown in the settings screen.
    pub const ALL: [Key; 9] = [
        Key::MicThreshold,
        Key::InputDevice,
        Key::OutputDevice,
        Key::JoinMuted,
        Key::StreamQuality,
        Key::StreamAudio,
        Key::WatchIn,
        Key::Notifications,
        Key::NotificationText,
    ];

    pub fn path(self) -> (&'static str, &'static str) {
        match self {
            Key::MicThreshold => ("voice", "mic_threshold_db"),
            Key::InputDevice => ("voice", "input_device"),
            Key::OutputDevice => ("voice", "output_device"),
            Key::JoinMuted => ("voice", "join_muted"),
            Key::AutoRejoin => ("voice", "auto_rejoin"),
            Key::StreamQuality => ("stream", "quality"),
            Key::StreamAudio => ("stream", "audio"),
            Key::WatchIn => ("stream", "watch_in"),
            Key::Notifications => ("notifications", "enabled"),
            Key::NotificationText => ("notifications", "show_text"),
        }
    }
}

/// Environment variables that override the file for one run.
pub const ENV_OVERRIDES: [(&str, Key); 2] =
    [("CHINWAG_NOTIFICATIONS", Key::Notifications), ("CHINWAG_STREAM_QUALITY", Key::StreamQuality)];

/// Written when the settings screen first saves; documents every key.
const TEMPLATE: &str = r#"# chinwag settings. Change them here or in chinwag's settings screen (press ,).
# CHINWAG_NOTIFICATIONS and CHINWAG_STREAM_QUALITY in the environment
# override the matching keys for one run.

[voice]
# Microphone level (dBFS) that turns your mic on. Lower = more sensitive.
mic_threshold_db = -50
# Microphone and speakers, by the ID shown in the settings screen
# (e.g. "pipewire:alsa_input.pci-0000_00_1f.3.analog-stereo").
# Leave them out to follow the system default.
# input_device = ""
# output_device = ""
# Start muted when you join a voice channel.
join_muted = false

[stream]
# Screen share quality: 480p30, 720p30 (the limit without Nitro), 720p60,
# 1080p30, 1080p60, 1440p60.
quality = "720p30"
# Audio to share with the screen: "ask" (choose each time), "none", or
# "desktop" (everything you hear except the voice call).
audio = "ask"
# Where other people's streams show when you watch them: "window" (a
# separate window), "terminal" (inside chinwag) or "both".
watch_in = "window"

[notifications]
# Desktop notifications for DMs and mentions.
enabled = true
# Show the message text in notifications (off: just who and where).
show_text = true
"#;

pub struct Config {
    pub settings: Settings,
    /// `None` for a config that is never saved (tests).
    path: Option<PathBuf>,
    /// Keys overridden by the environment this run, with the variable.
    overridden: Vec<(Key, &'static str)>,
    /// Set when the file couldn't be read; saving is refused so it isn't
    /// overwritten with defaults.
    broken: Option<String>,
    /// Problems to show at startup.
    pub warnings: Vec<String>,
}

impl Config {
    /// Settings with defaults only, never saved.
    pub fn in_memory() -> Self {
        Self { settings: Settings::default(), path: None, overridden: Vec::new(), broken: None, warnings: Vec::new() }
    }

    pub fn default_path() -> Option<PathBuf> {
        if let Some(p) = std::env::var_os(ENV_CONFIG).filter(|p| !p.is_empty()) {
            return Some(PathBuf::from(p));
        }
        dirs::config_dir().map(|d| d.join("chinwag").join("config.toml"))
    }

    /// Loads the config file and applies environment overrides.
    pub fn load() -> Self {
        let mut c = match Self::default_path() {
            Some(p) => Self::load_from(&p),
            None => Self::in_memory(),
        };
        c.apply_env(|k| std::env::var(k).ok());
        c
    }

    pub fn load_from(path: &Path) -> Self {
        let mut c = Self::in_memory();
        c.path = Some(path.to_path_buf());
        match std::fs::read_to_string(path) {
            Ok(text) => match parse(&text) {
                Ok((settings, warnings)) => {
                    c.settings = settings;
                    c.warnings = warnings;
                }
                Err(e) => {
                    let msg = format!("{}: {e}", path.display());
                    c.warnings.push(format!("Config file not used ({msg}); using defaults"));
                    c.broken = Some(msg);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let msg = format!("{}: {e}", path.display());
                c.warnings.push(format!("Could not read the config file ({msg}); using defaults"));
                c.broken = Some(msg);
            }
        }
        c
    }

    fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) {
        for (var, key) in ENV_OVERRIDES {
            let Some(v) = get(var).filter(|v| !v.is_empty()) else { continue };
            match key {
                Key::Notifications => self.settings.notifications.enabled = v != "0",
                Key::StreamQuality => {
                    if chinwag_stream::StreamSettings::from_quality(&v).is_none() {
                        self.warnings.push(format!("{var}={v} is not a quality like 720p30; ignoring it"));
                        continue;
                    }
                    self.settings.stream.quality = v.trim().to_lowercase();
                }
                _ => continue,
            }
            self.overridden.push((key, var));
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// The environment variable overriding `key` this run, if any.
    pub fn overridden_by(&self, key: Key) -> Option<&'static str> {
        self.overridden.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
    }

    /// Writes one setting to the file, keeping everything else in it.
    pub fn save(&mut self, key: Key) -> Result<(), String> {
        // Changing it in the app beats the environment from now on.
        self.overridden.retain(|(k, _)| *k != key);
        let Some(path) = self.path.clone() else { return Ok(()) };
        if let Some(b) = &self.broken {
            return Err(format!("Not saved: fix or remove the config file first ({b})"));
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => TEMPLATE.to_string(),
            Err(e) => return Err(format!("Could not read {}: {e}", path.display())),
        };
        let mut doc: DocumentMut =
            text.parse().map_err(|e| format!("Not saved: {} is not valid TOML: {e}", path.display()))?;
        set_key(&mut doc, key, &self.settings);
        write_atomic(&path, &doc.to_string()).map_err(|e| format!("Could not save {}: {e}", path.display()))
    }
}

fn parse(text: &str) -> Result<(Settings, Vec<String>), String> {
    let doc: DocumentMut = text.parse().map_err(|e: toml_edit::TomlError| e.to_string().trim().to_string())?;
    let mut settings: Settings =
        toml_edit::de::from_document(doc.clone()).map_err(|e| e.to_string().trim().to_string())?;
    let mut warnings = Vec::new();
    // Unknown keys are kept but reported, so typos don't go unnoticed.
    for (section, item) in doc.iter() {
        // auto_rejoin is no longer shown (stall detection is off) but still accepted.
        let known: Vec<&str> = Key::ALL
            .iter()
            .chain([Key::AutoRejoin].iter())
            .map(|k| k.path())
            .filter(|(s, _)| *s == section)
            .map(|(_, k)| k)
            .collect();
        if known.is_empty() {
            warnings.push(format!("Unknown config section [{section}]"));
            continue;
        }
        if let Some(t) = item.as_table_like() {
            for (k, _) in t.iter().filter(|(k, _)| !known.contains(k)) {
                warnings.push(format!("Unknown config key {section}.{k}"));
            }
        }
    }
    let (lo, hi) = THRESHOLD_RANGE;
    let v = &mut settings.voice;
    if !(lo..=hi).contains(&v.mic_threshold_db) {
        warnings.push(format!("voice.mic_threshold_db must be between {lo} and {hi}"));
        v.mic_threshold_db = v.mic_threshold_db.clamp(lo, hi);
    }
    for d in [&mut v.input_device, &mut v.output_device] {
        if d.as_deref().is_some_and(|s| s.trim().is_empty()) {
            *d = None;
        }
    }
    let q = &mut settings.stream.quality;
    if chinwag_stream::StreamSettings::from_quality(q).is_none() {
        warnings.push(format!("stream.quality \"{q}\" is not a quality like 720p30; using 720p30"));
        *q = StreamConfig::default().quality;
    }
    let a = &mut settings.stream.audio;
    if !STREAM_AUDIO.contains(&a.as_str()) {
        warnings.push(format!("stream.audio \"{a}\" must be ask, none or desktop; using ask"));
        *a = StreamConfig::default().audio;
    }
    let w = &mut settings.stream.watch_in;
    if !WATCH_IN.contains(&w.as_str()) {
        warnings.push(format!("stream.watch_in \"{w}\" must be window, terminal or both; using window"));
        *w = StreamConfig::default().watch_in;
    }
    Ok((settings, warnings))
}

fn set_key(doc: &mut DocumentMut, key: Key, s: &Settings) {
    let (section, name) = key.path();
    if !doc.contains_table(section) {
        doc.insert(section, Item::Table(Table::new()));
    }
    let Some(table) = doc[section].as_table_like_mut() else { return };
    let new = match key {
        Key::MicThreshold => {
            let db = s.voice.mic_threshold_db;
            if db.fract() == 0.0 { Some(value(db as i64)) } else { Some(value(f64::from(db))) }
        }
        Key::InputDevice => s.voice.input_device.clone().map(value),
        Key::OutputDevice => s.voice.output_device.clone().map(value),
        Key::JoinMuted => Some(value(s.voice.join_muted)),
        Key::AutoRejoin => Some(value(s.voice.auto_rejoin)),
        Key::StreamQuality => Some(value(s.stream.quality.clone())),
        Key::StreamAudio => Some(value(s.stream.audio.clone())),
        Key::WatchIn => Some(value(s.stream.watch_in.clone())),
        Key::Notifications => Some(value(s.notifications.enabled)),
        Key::NotificationText => Some(value(s.notifications.show_text)),
    };
    match new {
        Some(item) => match table.get_mut(name) {
            // Replace just the value so comments around the key stay.
            Some(Item::Value(old)) => {
                let decor = old.decor().clone();
                if let Item::Value(mut v) = item {
                    *v.decor_mut() = decor;
                    *old = v;
                }
            }
            _ => {
                table.insert(name, item);
            }
        },
        None => {
            table.remove(name);
        }
    }
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("chinwag-config-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("config.toml")
    }

    #[test]
    fn missing_file_gives_defaults_and_template_parses() {
        let c = Config::load_from(&temp_path("missing"));
        assert_eq!(c.settings, Settings::default());
        assert!(c.warnings.is_empty());
        let (s, w) = parse(TEMPLATE).unwrap();
        assert_eq!(s, Settings::default());
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn partial_file_and_warnings() {
        let (s, w) = parse(
            "[voice]\nmic_threshold_db = -42.5\njoin_muted = true\ninput_device = \"\"\ntypo = 1\n[stream]\nquality = \"potato\"\n[extra]\n",
        )
        .unwrap();
        assert_eq!(s.voice.mic_threshold_db, -42.5);
        assert!(s.voice.join_muted);
        assert!(s.voice.auto_rejoin, "missing keys keep their defaults");
        assert_eq!(s.voice.input_device, None);
        assert_eq!(s.stream.quality, "720p30");
        assert_eq!(w.len(), 3, "{w:?}");
        assert!(parse("[voice]\njoin_muted = \"yes\"\n").is_err());
        let (s, _) = parse("[voice]\nmic_threshold_db = -500\n").unwrap();
        assert_eq!(s.voice.mic_threshold_db, THRESHOLD_RANGE.0);
    }

    #[test]
    fn env_overrides() {
        let mut c = Config::in_memory();
        c.apply_env(|k| match k {
            "CHINWAG_NOTIFICATIONS" => Some("0".into()),
            "CHINWAG_STREAM_QUALITY" => Some("1080P60".into()),
            _ => None,
        });
        assert!(!c.settings.notifications.enabled);
        assert_eq!(c.settings.stream.quality, "1080p60");
        assert_eq!(c.overridden_by(Key::StreamQuality), Some("CHINWAG_STREAM_QUALITY"));
        let mut c = Config::in_memory();
        c.apply_env(|k| (k == "CHINWAG_STREAM_QUALITY").then(|| "huge".into()));
        assert_eq!(c.settings.stream.quality, "720p30");
        assert_eq!(c.warnings.len(), 1);
    }

    #[test]
    fn save_writes_template_then_edits_in_place() {
        let path = temp_path("save");
        let mut c = Config::load_from(&path);
        c.settings.voice.mic_threshold_db = -44.0;
        c.save(Key::MicThreshold).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("mic_threshold_db = -44\n"), "{text}");
        assert!(text.contains("# Microphone level (dBFS)"), "comments kept");

        // The user's own comments and keys survive later saves.
        std::fs::write(&path, text.replace("join_muted = false", "join_muted = false # mine\nfuture = 1")).unwrap();
        let mut c = Config::load_from(&path);
        assert_eq!(c.settings.voice.mic_threshold_db, -44.0);
        c.settings.voice.join_muted = true;
        c.save(Key::JoinMuted).unwrap();
        c.settings.voice.input_device = Some("pipewire:mic".into());
        c.save(Key::InputDevice).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("join_muted = true # mine"), "{text}");
        assert!(text.contains("future = 1"));
        assert!(text.contains("input_device = \"pipewire:mic\""));
        c.settings.voice.input_device = None;
        c.save(Key::InputDevice).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("input_device = \"pipewire:mic\""));
        assert_eq!(Config::load_from(&path).settings.voice.input_device, None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn broken_file_is_not_overwritten() {
        let path = temp_path("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[voice\n").unwrap();
        let mut c = Config::load_from(&path);
        assert_eq!(c.warnings.len(), 1);
        assert!(c.save(Key::JoinMuted).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[voice\n");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
