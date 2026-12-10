//! The settings screen (press `,`): what each setting is called, how it is
//! shown and how ←/→ change it. Drawing is in `ui.rs`, applying in `app.rs`.

use crate::config::{Config, Key, STREAM_AUDIO, THRESHOLD_RANGE, WATCH_IN};
use chinwag_voice::{DeviceInfo, MicTest};

/// Stream qualities offered (a custom one from the file is kept too).
pub const QUALITIES: [&str; 6] = ["480p30", "720p30", "720p60", "1080p30", "1080p60", "1440p60"];

pub struct SettingsView {
    /// Index into `Key::ALL`.
    pub selected: usize,
    pub inputs: Vec<DeviceInfo>,
    pub outputs: Vec<DeviceInfo>,
    /// Shows the mic level while not in a call.
    pub mic_test: Option<MicTest>,
    /// Result of the last change: (text, is_error).
    pub message: Option<(String, bool)>,
}

impl SettingsView {
    pub fn new(inputs: Vec<DeviceInfo>, outputs: Vec<DeviceInfo>) -> Self {
        Self { selected: 0, inputs, outputs, mic_test: None, message: None }
    }

    pub fn key(&self) -> Key {
        Key::ALL[self.selected.min(Key::ALL.len() - 1)]
    }

    pub fn move_by(&mut self, delta: isize) {
        let n = Key::ALL.len() as isize;
        self.selected = (self.selected as isize + delta).rem_euclid(n) as usize;
    }

    fn devices(&self, key: Key) -> &[DeviceInfo] {
        if key == Key::InputDevice { &self.inputs } else { &self.outputs }
    }

    /// Display name for a saved device ID.
    pub fn device_name(&self, key: Key, id: Option<&str>) -> String {
        match id {
            None => "System default".into(),
            Some(id) => match self.devices(key).iter().find(|d| d.id == id || d.name == id) {
                Some(d) => d.name.clone(),
                None => format!("{id} (not connected)"),
            },
        }
    }
}

pub fn section(key: Key) -> &'static str {
    match key {
        Key::MicThreshold | Key::InputDevice | Key::OutputDevice | Key::JoinMuted | Key::AutoRejoin => "VOICE",
        Key::StreamQuality | Key::StreamAudio | Key::WatchIn => "SCREEN SHARE",
        Key::Notifications | Key::NotificationText => "NOTIFICATIONS",
    }
}

pub fn label(key: Key) -> &'static str {
    match key {
        Key::MicThreshold => "Mic sensitivity",
        Key::InputDevice => "Microphone",
        Key::OutputDevice => "Speakers",
        Key::JoinMuted => "Join voice muted",
        Key::AutoRejoin => "Rejoin stuck calls",
        Key::StreamQuality => "Stream quality",
        Key::StreamAudio => "Stream audio",
        Key::WatchIn => "Watch streams in",
        Key::Notifications => "Desktop notifications",
        Key::NotificationText => "Show message text",
    }
}

pub fn help(key: Key) -> &'static str {
    match key {
        Key::MicThreshold => {
            "How loud you have to be before your mic turns on. Talk normally: the bar should pass the line, and \
             stay below it when you're quiet. Lower numbers pick up quieter sounds. ←→ 1 dB, Shift+←→ 5 dB."
        }
        Key::InputDevice => "The microphone to use. A change applies right away, also during a call.",
        Key::OutputDevice => "Where other people's voices play. A change applies right away, also during a call.",
        Key::JoinMuted => "Start with your microphone muted when you join a voice channel (press m to talk).",
        Key::AutoRejoin => {
            "If someone is talking but none of their audio reaches you for 6 seconds, leave and rejoin the \
             channel (this fixes a known encryption hiccup). Off: only show a warning."
        }
        Key::StreamQuality => {
            "Resolution and frame rate for screen sharing. Above 720p30 needs Discord Nitro. Applies to the \
             next stream you start."
        }
        Key::StreamAudio => {
            "Sound to share along with your screen. Ask: choose when you press S (screen only, all desktop \
             audio, or one app). All desktop audio leaves out the voice call itself."
        }
        Key::WatchIn => {
            "Where other people's streams show when you watch them: a separate window, inside chinwag's chat \
             pane, or both. Press V while watching to show or hide the picture in chinwag."
        }
        Key::Notifications => "Desktop notifications for DMs and mentions, except in the channel you're looking at.",
        Key::NotificationText => "Show the message text in notifications. Off: only who wrote and where.",
    }
}

fn on_off(b: bool) -> String {
    if b { "on".into() } else { "off".into() }
}

pub fn value_text(cfg: &Config, view: &SettingsView, key: Key) -> String {
    let s = &cfg.settings;
    match key {
        Key::MicThreshold => format!("{:.0} dB", s.voice.mic_threshold_db),
        Key::InputDevice => view.device_name(key, s.voice.input_device.as_deref()),
        Key::OutputDevice => view.device_name(key, s.voice.output_device.as_deref()),
        Key::JoinMuted => on_off(s.voice.join_muted),
        Key::AutoRejoin => on_off(s.voice.auto_rejoin),
        Key::StreamQuality => s.stream.quality.clone(),
        Key::WatchIn => match s.stream.watch_in.as_str() {
            "terminal" => "This terminal".into(),
            "both" => "Window and terminal".into(),
            _ => "Separate window".into(),
        },
        Key::StreamAudio => match s.stream.audio.as_str() {
            "none" => "Screen only".into(),
            "desktop" => "All desktop audio".into(),
            _ => "Ask each time".into(),
        },
        Key::Notifications => on_off(s.notifications.enabled),
        Key::NotificationText => on_off(s.notifications.show_text),
    }
}

/// Moves `i` by `step` through `n` options, wrapping around.
fn cycle(i: usize, n: usize, step: i32) -> usize {
    (i as i64 + i64::from(step.signum())).rem_euclid(n.max(1) as i64) as usize
}

/// Changes a setting: `step` is ±1 (±5 for big steps on the threshold).
/// Returns whether it changed.
pub fn adjust(cfg: &mut Config, view: &SettingsView, key: Key, step: i32) -> bool {
    let s = &mut cfg.settings;
    match key {
        Key::MicThreshold => {
            let (lo, hi) = THRESHOLD_RANGE;
            let old = s.voice.mic_threshold_db;
            s.voice.mic_threshold_db = (old.round() + step as f32).clamp(lo, hi);
            s.voice.mic_threshold_db != old
        }
        Key::InputDevice | Key::OutputDevice => {
            let current = if key == Key::InputDevice { &mut s.voice.input_device } else { &mut s.voice.output_device };
            let mut options: Vec<Option<String>> = vec![None];
            if let Some(c) = current.as_ref().filter(|c| !view.devices(key).iter().any(|d| &d.id == *c)) {
                options.push(Some(c.clone()));
            }
            options.extend(view.devices(key).iter().map(|d| Some(d.id.clone())));
            if options.len() < 2 {
                return false;
            }
            let i = options.iter().position(|o| o == current).unwrap_or(0);
            *current = options[cycle(i, options.len(), step)].clone();
            true
        }
        Key::JoinMuted => {
            s.voice.join_muted = !s.voice.join_muted;
            true
        }
        Key::AutoRejoin => {
            s.voice.auto_rejoin = !s.voice.auto_rejoin;
            true
        }
        Key::StreamQuality => {
            let mut options: Vec<String> = QUALITIES.iter().map(|q| q.to_string()).collect();
            if !options.contains(&s.stream.quality) {
                options.insert(0, s.stream.quality.clone());
            }
            let i = options.iter().position(|o| *o == s.stream.quality).unwrap_or(0);
            s.stream.quality = options[cycle(i, options.len(), step)].clone();
            true
        }
        Key::StreamAudio => {
            let i = STREAM_AUDIO.iter().position(|a| *a == s.stream.audio).unwrap_or(0);
            s.stream.audio = STREAM_AUDIO[cycle(i, STREAM_AUDIO.len(), step)].to_string();
            true
        }
        Key::WatchIn => {
            let i = WATCH_IN.iter().position(|a| *a == s.stream.watch_in).unwrap_or(0);
            s.stream.watch_in = WATCH_IN[cycle(i, WATCH_IN.len(), step)].to_string();
            true
        }
        Key::Notifications => {
            s.notifications.enabled = !s.notifications.enabled;
            true
        }
        Key::NotificationText => {
            s.notifications.show_text = !s.notifications.show_text;
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: name.into() }
    }

    #[test]
    fn adjusting_values() {
        let mut cfg = Config::in_memory();
        let view = SettingsView::new(vec![dev("pw:a", "Mic A"), dev("pw:b", "Mic B")], vec![]);
        assert!(adjust(&mut cfg, &view, Key::MicThreshold, -5));
        assert_eq!(cfg.settings.voice.mic_threshold_db, -55.0);
        cfg.settings.voice.mic_threshold_db = THRESHOLD_RANGE.1;
        assert!(!adjust(&mut cfg, &view, Key::MicThreshold, 1), "clamped at the top");

        // Devices: default -> A -> B -> default, and backwards.
        adjust(&mut cfg, &view, Key::InputDevice, 1);
        assert_eq!(cfg.settings.voice.input_device.as_deref(), Some("pw:a"));
        assert_eq!(value_text(&cfg, &view, Key::InputDevice), "Mic A");
        adjust(&mut cfg, &view, Key::InputDevice, 1);
        adjust(&mut cfg, &view, Key::InputDevice, 1);
        assert_eq!(cfg.settings.voice.input_device, None);
        adjust(&mut cfg, &view, Key::InputDevice, -1);
        assert_eq!(cfg.settings.voice.input_device.as_deref(), Some("pw:b"));
        assert!(!adjust(&mut cfg, &view, Key::OutputDevice, 1), "no speakers listed: nothing to pick");

        // A saved device that isn't connected stays reachable.
        cfg.settings.voice.input_device = Some("pw:gone".into());
        assert_eq!(value_text(&cfg, &view, Key::InputDevice), "pw:gone (not connected)");
        adjust(&mut cfg, &view, Key::InputDevice, 1);
        assert_eq!(cfg.settings.voice.input_device.as_deref(), Some("pw:a"));

        assert!(adjust(&mut cfg, &view, Key::StreamQuality, 1));
        assert_eq!(cfg.settings.stream.quality, "720p60");
        cfg.settings.stream.quality = "900p24".into();
        adjust(&mut cfg, &view, Key::StreamQuality, 1);
        assert_eq!(cfg.settings.stream.quality, "480p30");

        assert_eq!(value_text(&cfg, &view, Key::StreamAudio), "Ask each time");
        adjust(&mut cfg, &view, Key::StreamAudio, 1);
        assert_eq!(cfg.settings.stream.audio, "none");
        adjust(&mut cfg, &view, Key::StreamAudio, -1);
        adjust(&mut cfg, &view, Key::StreamAudio, -1);
        assert_eq!(value_text(&cfg, &view, Key::StreamAudio), "All desktop audio");

        adjust(&mut cfg, &view, Key::NotificationText, 1);
        assert_eq!(value_text(&cfg, &view, Key::NotificationText), "off");
    }

    #[test]
    fn selection_wraps() {
        let mut v = SettingsView::new(vec![], vec![]);
        v.move_by(-1);
        assert_eq!(v.key(), Key::NotificationText);
        v.move_by(1);
        assert_eq!(v.key(), Key::MicThreshold);
    }
}
