//! Drawing. Reads the store under a short-lived lock and renders the panes.

use crate::app::{
    App, AudioPicker, Compose, Conn, EntryKind, Focus, StreamPhase, SwitchKind, Switcher, VoicePhase, WatchPhase,
    display_path, entries_for,
};
use crate::config::Key;
use crate::render::{self, Ctx, dim};
use crate::settings;
use chinwag_core::Store;
use chinwag_core::model::Message;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, List, ListItem, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const SELECTED_BG: Color = Color::Rgb(45, 45, 68);
const MENTION_BG: Color = Color::Rgb(58, 48, 22);

pub fn draw(f: &mut Frame, app: &mut App) {
    app.kitty_area = None;
    let client = app.client.clone();
    let st = client.store();
    let area = f.area();
    let [main, status] = Layout::vertical([Constraint::Min(3), Constraint::Length(1)]).areas(area);
    let (gw, cw) = if area.width < 100 { (18, 22) } else { (26, 30) };
    let [guilds, channels, chat] =
        Layout::horizontal([Constraint::Length(gw), Constraint::Length(cw), Constraint::Min(20)]).areas(main);

    draw_guilds(f, app, &st, guilds);
    draw_channels(f, app, &st, channels);
    draw_chat(f, app, &st, chat);
    draw_status(f, app, &st, status);
    if let Some(sw) = &app.switcher {
        draw_switcher(f, sw, area);
    }
    if app.settings.is_some() {
        draw_settings(f, app, area);
    }
    if let Some(p) = &app.audio_picker {
        draw_audio_picker(f, p, area);
    }
    if app.show_help {
        draw_help(f, area);
    }
}

fn draw_switcher(f: &mut Frame, sw: &Switcher, area: Rect) {
    let w = 76.min(area.width.saturating_sub(2));
    let h = (sw.items.len().max(1) as u16 + 4).min(area.height);
    let [rect] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(area);
    let rect = Rect { y: area.y + (area.height.saturating_sub(h)) / 4, height: h, ..rect };
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::Cyan))
        .title(" Jump to ")
        .title_bottom(Line::from(Span::styled(
            " ↑↓ choose · Enter go · Esc close · @ DMs  # channels  * servers ",
            dim(),
        )));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.height < 2 {
        return;
    }
    let width = inner.width as usize;

    // Query line
    let query_area = Rect { height: 1, ..inner };
    let (rows, cursor) = sw.query.layout(width.saturating_sub(2).max(1));
    let shown = rows.last().cloned().unwrap_or_default();
    let line = if sw.query.is_empty() {
        Line::from(vec![
            Span::styled("> ", Style::new().fg(Color::Cyan)),
            Span::styled("Type a channel, DM or server name", dim()),
        ])
    } else {
        Line::from(vec![Span::styled("> ", Style::new().fg(Color::Cyan)), Span::raw(shown)])
    };
    f.render_widget(Paragraph::new(line), query_area);
    f.set_cursor_position((inner.x + 2 + cursor.1 as u16, inner.y));

    // Results
    let list_area = Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner };
    if sw.items.is_empty() {
        f.render_widget(Paragraph::new(Span::styled("  No matches", dim())), list_area);
        return;
    }
    let lines: Vec<Line> = sw
        .items
        .iter()
        .enumerate()
        .take(list_area.height as usize)
        .map(|(i, it)| {
            let icon = match it.kind {
                SwitchKind::Dm => "@ ",
                SwitchKind::Text => "# ",
                SwitchKind::Voice => "🔊 ",
                SwitchKind::Server => "* ",
            };
            let badge = if it.mentions > 0 { format!(" {} ", it.mentions) } else { String::new() };
            let marker = if it.unread || it.mentions > 0 { "● " } else { "  " };
            let detail_w = (width / 3).min(it.detail.width() + 2);
            let label_w = width.saturating_sub(marker.width() + icon.width() + detail_w + badge.width() + 1);
            let label = truncate(&it.label, label_w);
            let pad = label_w.saturating_sub(label.width());
            let label_style = if it.unread || it.mentions > 0 {
                Style::new().fg(Color::White).add_modifier(Modifier::BOLD)
            } else {
                Style::new().fg(Color::Gray)
            };
            let mut spans = vec![
                Span::styled(marker, Style::new().fg(Color::White)),
                Span::styled(icon, dim()),
                Span::styled(label, label_style),
                Span::raw(" ".repeat(pad)),
                Span::styled(truncate(&format!("  {}", it.detail), detail_w), dim()),
            ];
            if !badge.is_empty() {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    badge,
                    Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD),
                ));
            }
            let mut line = Line::from(spans);
            if i == sw.selected {
                let used: usize = line.spans.iter().map(|s| s.content.width()).sum();
                if used < width {
                    line.spans.push(Span::raw(" ".repeat(width - used)));
                }
                line.style = Style::new().bg(SELECTED_BG);
            }
            line
        })
        .collect();
    f.render_widget(Paragraph::new(lines), list_area);
}

/// The level meter covers this range (dBFS).
const METER_RANGE: (f32, f32) = (-90.0, -10.0);

/// A bar from -90 to -10 dBFS with the threshold marked.
fn meter_line(level: f32, active: bool, threshold: f32, width: usize, from_call: bool) -> Line<'static> {
    let (lo, hi) = METER_RANGE;
    let pos = |db: f32| (((db - lo) / (hi - lo)).clamp(0.0, 1.0) * width as f32).round() as usize;
    let (filled, mark) = (pos(level), pos(threshold).min(width.saturating_sub(1)));
    let bar_style = if active { Style::new().fg(Color::Green) } else { Style::new().fg(Color::Gray) };
    let mut spans = vec![Span::styled("▕", dim())];
    for i in 0..width {
        spans.push(if i == mark {
            Span::styled("┃", Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD))
        } else if i < filled {
            Span::styled("█", bar_style)
        } else {
            Span::styled("░", Style::new().fg(Color::DarkGray))
        });
    }
    spans.push(Span::styled("▏", dim()));
    let shown = if level <= lo { "  -∞ dB".to_string() } else { format!("{level:>4.0} dB") };
    spans.push(Span::styled(format!(" {shown} "), Style::new().fg(Color::Gray)));
    let state = match (active, from_call) {
        (true, true) => Span::styled("talking", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)),
        (true, false) => Span::styled("mic on", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)),
        (false, _) => Span::styled("quiet", dim()),
    };
    spans.push(state);
    Line::from(spans)
}

fn draw_settings(f: &mut Frame, app: &App, area: Rect) {
    let Some(view) = &app.settings else { return };
    let cfg = &app.config;
    let w = 78.min(area.width.saturating_sub(2));
    let inner_w = w.saturating_sub(2) as usize;
    let label_w = 24;
    let value_w = inner_w.saturating_sub(label_w + 6);
    let selected = view.key();

    let mut lines: Vec<Line> = Vec::new();
    let mut section = "";
    for key in Key::ALL {
        if settings::section(key) != section {
            section = settings::section(key);
            if !lines.is_empty() {
                lines.push(Line::raw(""));
            }
            lines.push(Line::from(Span::styled(
                format!(" {section}"),
                Style::new().fg(Color::DarkGray).add_modifier(Modifier::BOLD),
            )));
        }
        let is_sel = key == selected;
        let value = truncate(&settings::value_text(cfg, view, key), value_w);
        let value_style = if is_sel {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::Gray)
        };
        let mut spans = vec![
            Span::styled(if is_sel { " › " } else { "   " }, Style::new().fg(Color::Cyan)),
            Span::styled(format!("{:<label_w$}", settings::label(key)), Style::new().fg(Color::White)),
        ];
        if is_sel {
            spans.push(Span::styled("◂ ", Style::new().fg(Color::Cyan)));
            spans.push(Span::styled(value, value_style));
            spans.push(Span::styled(" ▸", Style::new().fg(Color::Cyan)));
        } else {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(value, value_style));
        }
        if cfg.overridden_by(key).is_some() {
            spans.push(Span::styled(" (env)", Style::new().fg(Color::Yellow)));
        }
        let mut line = Line::from(spans);
        if is_sel {
            let used: usize = line.spans.iter().map(|s| s.content.width()).sum();
            line.spans.push(Span::raw(" ".repeat(inner_w.saturating_sub(used))));
            line.style = Style::new().bg(SELECTED_BG);
        }
        lines.push(line);
        if key == Key::MicThreshold {
            let threshold = cfg.settings.voice.mic_threshold_db;
            let meter = match app.mic_meter() {
                Some((_, _, Some(problem), _)) => Line::from(Span::styled(
                    format!("     {}", truncate(&problem, inner_w - 5)),
                    Style::new().fg(Color::Red),
                )),
                Some((level, active, None, from_call)) => {
                    let bar_w = inner_w.saturating_sub(5 + 2 + 9 + 8);
                    let mut l = meter_line(level, active, threshold, bar_w, from_call);
                    l.spans.insert(0, Span::raw("     "));
                    l
                }
                None => Line::from(Span::styled("     Select this row to test your microphone", dim())),
            };
            lines.push(meter);
        }
    }

    // Help for the selected setting.
    lines.push(Line::from(Span::styled("─".repeat(inner_w), Style::new().fg(Color::DarkGray))));
    let mut help: Vec<String> = vec![settings::help(selected).to_string()];
    if matches!(selected, Key::InputDevice | Key::OutputDevice) {
        let id = if selected == Key::InputDevice {
            &cfg.settings.voice.input_device
        } else {
            &cfg.settings.voice.output_device
        };
        if let Some(id) = id {
            help.push(format!("ID: {id}"));
        }
    }
    if let Some(var) = cfg.overridden_by(selected) {
        help.push(format!("{var} sets this for this run; a change here is saved and used instead."));
    }
    let help_style = Style::new().fg(Color::Gray);
    for h in help {
        for row in wrap_text(&h, inner_w.saturating_sub(2)) {
            lines.push(Line::from(Span::styled(format!(" {row}"), help_style)));
        }
    }
    let footer = match &view.message {
        Some((m, true)) => Span::styled(format!(" {}", truncate(m, inner_w - 1)), Style::new().fg(Color::Red)),
        Some((m, false)) => Span::styled(format!(" {}", truncate(m, inner_w - 1)), Style::new().fg(Color::Green)),
        None => Span::styled(format!(" File: {}", cfg.path().map_or("(not saved)".into(), display_path)), dim()),
    };
    lines.push(Line::from(footer));

    let h = (lines.len() as u16 + 2).min(area.height);
    let [v] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
    let [rect] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(v);
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::Cyan))
        .title(" Settings ")
        .title_bottom(Line::from(Span::styled(" ↑↓ choose · ←→ change · Esc close ", dim())));
    // Keep the selected row visible on short terminals.
    let inner_h = h.saturating_sub(2) as usize;
    let sel_line = lines.iter().position(|l| l.spans.first().is_some_and(|s| s.content == " › ")).unwrap_or(0);
    let scroll = (sel_line + 2).saturating_sub(inner_h);
    f.render_widget(Paragraph::new(lines).block(block).scroll((scroll as u16, 0)), rect);
}

fn draw_audio_picker(f: &mut Frame, p: &AudioPicker, area: Rect) {
    let w = 64.min(area.width.saturating_sub(2));
    let inner_w = w.saturating_sub(2) as usize;
    let mut lines: Vec<Line> = vec![Line::from(Span::styled(" What should viewers hear?", dim())), Line::raw("")];
    for (i, (choice, detail)) in p.items.iter().enumerate() {
        let sel = i == p.selected;
        let label = choice.label();
        let mut line = Line::from(vec![
            Span::styled(if sel { " › " } else { "   " }, Style::new().fg(Color::Cyan)),
            Span::styled(
                label.clone(),
                if sel {
                    Style::new().fg(Color::White).add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(Color::Gray)
                },
            ),
            Span::styled(truncate(&format!("  {detail}"), inner_w.saturating_sub(label.width() + 3)), dim()),
        ]);
        if sel {
            let used: usize = line.spans.iter().map(|s| s.content.width()).sum();
            line.spans.push(Span::raw(" ".repeat(inner_w.saturating_sub(used))));
            line.style = Style::new().bg(SELECTED_BG);
        }
        lines.push(line);
    }
    if p.loading {
        lines.push(Line::from(Span::styled("   Looking for apps playing audio…", dim())));
    }
    if let Some(e) = &p.error {
        lines.push(Line::from(Span::styled(format!(" {}", truncate(e, inner_w - 1)), Style::new().fg(Color::Red))));
    }
    let h = (lines.len() as u16 + 2).min(area.height);
    let [v] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
    let [rect] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(v);
    f.render_widget(Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(Color::Cyan))
        .title(" Share your screen ")
        .title_bottom(Line::from(Span::styled(" ↑↓ choose · Enter share · Esc cancel ", dim())));
    f.render_widget(Paragraph::new(lines).block(block), rect);
}

/// Word-wraps plain text to `width` columns.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut rows = vec![String::new()];
    for word in text.split_whitespace() {
        let row = rows.last_mut().expect("never empty");
        if !row.is_empty() && row.width() + 1 + word.width() > width {
            rows.push(word.to_string());
        } else {
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
    }
    rows
}

fn pane(title: Line<'static>, focused: bool) -> Block<'static> {
    let color = if focused { Color::Cyan } else { Color::DarkGray };
    Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().fg(color)).title(title)
}

/// Truncates to `max` columns, adding an ellipsis if cut.
fn truncate(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > max {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn entry_line(
    icon: &str,
    label: &str,
    unread: bool,
    mentions: u32,
    muted: bool,
    width: usize,
    open: bool,
) -> Line<'static> {
    let badge = if mentions > 0 { format!(" {mentions} ") } else { String::new() };
    let avail = width.saturating_sub(icon.width() + badge.width() + 1);
    let mut style = if muted {
        Style::new().fg(Color::DarkGray)
    } else if unread {
        Style::new().fg(Color::White).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::Gray)
    };
    if open {
        style = style.fg(Color::Cyan);
    }
    let name = truncate(label, avail);
    let pad = avail.saturating_sub(name.width());
    let mut spans = vec![Span::styled(icon.to_string(), dim()), Span::styled(name, style)];
    if mentions > 0 {
        spans.push(Span::raw(" ".repeat(pad + 1)));
        spans.push(Span::styled(badge, Style::new().fg(Color::White).bg(Color::Red).add_modifier(Modifier::BOLD)));
    }
    Line::from(spans)
}

fn draw_guilds(f: &mut Frame, app: &mut App, st: &Store, area: Rect) {
    let count = st.guilds.len() + 1;
    app.guild_idx = app.guild_idx.min(count - 1);
    let width = area.width.saturating_sub(3) as usize;
    let dm_mentions = st.dm_mentions();
    let mut items = vec![ListItem::new(entry_line(
        if dm_mentions > 0 { "● " } else { "  " },
        "Direct Messages",
        dm_mentions > 0,
        dm_mentions,
        false,
        width,
        false,
    ))];
    for g in &st.guilds {
        let (unread, mentions) = st.guild_unread(g);
        let muted = st.is_guild_muted(g.id);
        let icon = if unread && !muted { "● " } else { "  " };
        let label = if g.unavailable { format!("{} (unavailable)", g.name) } else { g.name.clone() };
        items.push(ListItem::new(entry_line(icon, &label, unread, mentions, muted, width, false)));
    }
    app.guild_list.select(Some(app.guild_idx));
    let list = List::new(items)
        .block(pane(Line::from(" Servers "), app.focus == Focus::Guilds))
        .highlight_style(Style::new().bg(SELECTED_BG));
    f.render_stateful_widget(list, area, &mut app.guild_list);
}

fn draw_channels(f: &mut Frame, app: &mut App, st: &Store, area: Rect) {
    let entries = entries_for(st, app.guild_idx, app.voice.as_ref());
    let title = if app.guild_idx == 0 {
        "Direct Messages".to_string()
    } else {
        st.guilds.get(app.guild_idx - 1).map_or(String::new(), |g| g.name.clone())
    };
    let width = area.width.saturating_sub(3) as usize;
    let block =
        pane(Line::from(format!(" {} ", truncate(&title, width.saturating_sub(2)))), app.focus == Focus::Channels);

    if entries.is_empty() {
        let msg = match app.conn {
            Conn::Online => "Nothing here",
            _ => "Loading…",
        };
        f.render_widget(Paragraph::new(Span::styled(msg, dim())).block(block), area);
        return;
    }
    // Keep the selection on a selectable row.
    app.channel_idx = app.channel_idx.min(entries.len() - 1);
    if !entries[app.channel_idx].selectable()
        && let Some(i) = (app.channel_idx..entries.len()).find(|&i| entries[i].selectable())
    {
        app.channel_idx = i;
    }
    let items: Vec<ListItem> = entries
        .iter()
        .map(|e| {
            let open = app.open == Some(e.id);
            let line = match e.kind {
                EntryKind::Category => Line::from(Span::styled(
                    truncate(&e.label.to_uppercase(), width),
                    Style::new().fg(Color::DarkGray).add_modifier(Modifier::BOLD),
                )),
                EntryKind::Text => entry_line("# ", &e.label, e.unread, e.mentions, e.muted, width, open),
                EntryKind::Forum => entry_line("≡ ", &e.label, false, e.mentions, true, width, open),
                EntryKind::Voice => {
                    let joined = app.voice.as_ref().is_some_and(|v| v.channel == e.id);
                    entry_line("🔊 ", &e.label, false, e.mentions, e.muted, width, open || joined)
                }
                EntryKind::VoiceMember => {
                    let mut tags = String::new();
                    if app.watching.as_ref().is_some_and(|w| w.user == e.id) {
                        tags.push_str(" ▶ watching");
                    } else if e.live {
                        tags.push_str(" LIVE");
                    }
                    if e.deaf {
                        tags.push_str(" (deafened)");
                    } else if e.muted {
                        tags.push_str(" (muted)");
                    }
                    let name_w = width.saturating_sub(5 + tags.width());
                    let style = if e.speaking {
                        Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)
                    } else {
                        Style::new().fg(Color::Gray)
                    };
                    Line::from(vec![
                        Span::raw("   "),
                        Span::styled(if e.speaking { "● " } else { "· " }, if e.speaking { style } else { dim() }),
                        Span::styled(truncate(&e.label, name_w), style),
                        Span::styled(tags, dim()),
                    ])
                }
                EntryKind::Dm => entry_line("@ ", &e.label, e.unread, e.mentions, e.muted, width, open),
            };
            ListItem::new(line)
        })
        .collect();
    app.channel_list.select(Some(app.channel_idx));
    let list = List::new(items).block(block).highlight_style(Style::new().bg(SELECTED_BG));
    f.render_stateful_widget(list, area, &mut app.channel_list);
}

fn day_separator(m: &Message, width: usize) -> Line<'static> {
    let label = format!(" {} ", render::local_time(m).format("%A, %B %-d %Y"));
    let side = width.saturating_sub(label.width()) / 2;
    Line::from(Span::styled(format!("{}{label}{}", "─".repeat(side), "─".repeat(side)), dim()))
}

fn draw_chat(f: &mut Frame, app: &mut App, st: &Store, area: Rect) {
    let open = app.open.and_then(|id| st.channels.get(&id));
    let prefix = match open {
        Some(c) if c.is_private() => "@",
        Some(_) => "#",
        None => "",
    };
    let name = open.map(|c| st.channel_name(c)).unwrap_or_default();

    // Input box size
    let input_inner_w = area.width.saturating_sub(2) as usize;
    let (rows, cursor) = app.input.layout(input_inner_w);
    let max_rows = 6;
    let shown_rows = rows.len().clamp(1, max_rows);
    let [msgs_area, typing_area, input_area] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(1), Constraint::Length(shown_rows as u16 + 2)])
            .areas(area);

    let msgs_area = draw_inline_video(f, app, msgs_area);

    // ---- messages
    let mut title = vec![Span::styled(
        if open.is_some() { format!(" {prefix}{name} ") } else { " chinwag ".into() },
        Style::new().add_modifier(Modifier::BOLD),
    )];
    if let Some(topic) = open.and_then(|c| c.topic.as_ref()).filter(|t| !t.is_empty()) {
        let room = (msgs_area.width as usize).saturating_sub(name.width() + 8);
        if room > 10 {
            title.push(Span::styled(truncate(&topic.replace('\n', " "), room), dim()));
            title.push(Span::raw(" "));
        }
    }
    let mut block = pane(Line::from(title), app.focus == Focus::Messages);
    if app.scroll > 0 {
        block = block.title_bottom(
            Line::from(Span::styled(" ↓ newer messages below (G) ", Style::new().fg(Color::Yellow))).right_aligned(),
        );
    }
    let inner = block.inner(msgs_area);
    f.render_widget(block, msgs_area);
    app.msg_height = inner.height as usize;

    match app.open {
        None => {
            let me = st.me.as_ref().map(|u| u.username.clone()).unwrap_or_default();
            let text = vec![
                Line::from(Span::styled("Welcome to chinwag", Style::new().add_modifier(Modifier::BOLD))),
                Line::from(""),
                Line::from(if me.is_empty() {
                    "Connecting to Discord…".to_string()
                } else {
                    format!("Logged in as {me}.")
                }),
                Line::from(""),
                Line::from("Pick a server with j/k and Enter, then a channel with Enter."),
                Line::from("Press ? for all keys."),
            ];
            f.render_widget(Paragraph::new(text).alignment(Alignment::Center).wrap(Wrap { trim: true }), inner);
        }
        Some(ch) => draw_messages(f, app, st, ch, &name, prefix, inner),
    }

    // ---- typing
    if let Some(ch) = app.open {
        let names: Vec<&str> =
            st.typing.get(&ch).map(|v| v.iter().map(|t| t.name.as_str()).collect()).unwrap_or_default();
        let text = match names.len() {
            0 => String::new(),
            1 => format!("{} is typing…", names[0]),
            2 => format!("{} and {} are typing…", names[0], names[1]),
            3 => format!("{}, {} and {} are typing…", names[0], names[1], names[2]),
            _ => "Several people are typing…".into(),
        };
        f.render_widget(
            Paragraph::new(Span::styled(format!(" {text}"), dim().add_modifier(Modifier::ITALIC))),
            typing_area,
        );
    }

    // ---- input
    let focused = app.focus == Focus::Input;
    let input_title = match (app.compose, open) {
        (_, None) => " Message ".to_string(),
        (Compose::New, Some(_)) => format!(" Message {prefix}{} ", truncate(&name, 40)),
        (Compose::Reply(id), Some(c)) => {
            let who = st
                .messages
                .get(&c.id)
                .and_then(|cm| cm.messages.iter().find(|m| m.id == id))
                .map(|m| st.author_name(m))
                .unwrap_or_else(|| "message".into());
            format!(" Replying to {who} · Esc to cancel ")
        }
        (Compose::Edit(_), Some(_)) => " Editing message · Enter to save · Esc to cancel ".into(),
    };
    let block = pane(Line::from(input_title), focused);
    let inner = block.inner(input_area);
    f.render_widget(block, input_area);
    if app.input.is_empty() {
        let hint =
            if focused { "Type a message · Enter to send · Alt+Enter for a new line" } else { "Press i to type" };
        f.render_widget(Paragraph::new(Span::styled(hint, dim())), inner);
    } else {
        let first = cursor.0.saturating_sub(max_rows - 1);
        let lines: Vec<Line> = rows.iter().skip(first).take(max_rows).map(|r| Line::raw(r.clone())).collect();
        f.render_widget(Paragraph::new(lines), inner);
    }
    if focused && !app.show_help {
        let first = cursor.0.saturating_sub(max_rows - 1);
        f.set_cursor_position((inner.x + cursor.1 as u16, inner.y + (cursor.0 - first) as u16));
    }
}

/// The stream being watched, above the messages. Returns the space left.
fn draw_inline_video(f: &mut Frame, app: &mut App, area: Rect) -> Rect {
    let Some(w) = app.watching.as_ref().filter(|w| w.inline) else { return area };
    if area.height < 8 || area.width < 12 {
        return area;
    }
    let frame = app.watch_frames().and_then(|s| s.latest());
    let cols = area.width - 2;
    let wanted = match &frame {
        Some(fr) => crate::graphics::rows_for(cols, fr.width, fr.height),
        None => 3,
    };
    let rows = wanted.clamp(3, (area.height * 3 / 5).max(3));
    let [video, rest] = Layout::vertical([Constraint::Length(rows + 2), Constraint::Min(3)]).areas(area);
    let title = match w.size {
        Some((vw, vh)) => format!(" ▶ {} · {vw}×{vh} · V hide · W stop ", w.name),
        None => format!(" ▶ {} · V hide · W stop ", w.name),
    };
    let block = pane(Line::from(Span::styled(title, Style::new().fg(Color::Magenta))), false);
    let inner = block.inner(video);
    f.render_widget(block, video);
    let popup_open = app.show_help || app.switcher.is_some() || app.settings.is_some() || app.audio_picker.is_some();
    match frame {
        None => {
            let text = if w.paused { "Paused" } else { "Waiting for the picture…" };
            f.render_widget(Paragraph::new(Span::styled(text, dim())).alignment(Alignment::Center), inner);
        }
        Some(fr) => match crate::graphics::mode() {
            // Kitty pictures sit above the text, so keep the cells empty and
            // leave them out while a popup covers the screen.
            crate::graphics::Graphics::Kitty => {
                f.render_widget(Clear, inner);
                if !popup_open {
                    app.kitty_area = Some(inner);
                }
            }
            crate::graphics::Graphics::HalfBlocks => {
                f.render_widget(
                    Paragraph::new(crate::graphics::halfblock_lines(&fr, inner.width, inner.height)),
                    inner,
                );
            }
        },
    }
    rest
}

fn draw_messages(
    f: &mut Frame,
    app: &mut App,
    st: &Store,
    ch: chinwag_core::Id,
    name: &str,
    prefix: &str,
    inner: Rect,
) {
    let Some(cm) = st.messages.get(&ch) else {
        let msg = if app.is_loading(ch) { "Loading messages…" } else { "No messages loaded" };
        f.render_widget(Paragraph::new(Span::styled(msg, dim())).alignment(Alignment::Center), inner);
        return;
    };
    let guild = st.channels.get(&ch).and_then(|c| c.guild_id).and_then(|g| st.guild(g));
    let ctx = Ctx { store: st, guild, me: st.my_id() };
    let width = inner.width as usize;

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut ranges: Vec<(chinwag_core::Id, usize, usize)> = Vec::new();
    if cm.reached_start {
        lines.push(Line::from(Span::styled(format!("This is the beginning of {prefix}{name}."), dim())));
    } else if app.is_loading(ch) {
        lines.push(Line::from(Span::styled("Loading older messages…", dim())));
    }
    let mut prev: Option<&Message> = None;
    for m in &cm.messages {
        let new_day = prev.is_none_or(|p| render::local_time(p).date_naive() != render::local_time(m).date_naive());
        if new_day {
            lines.push(day_separator(m, width));
        }
        let header = new_day || render::starts_group(prev, m);
        if header && prev.is_some() && !new_day {
            lines.push(Line::raw(""));
        }
        let start = lines.len();
        let mut ml = render::message_lines(&ctx, m, width, header);
        let bg = if app.msg_sel == Some(m.id) {
            Some(SELECTED_BG)
        } else if render::mentions_me(&ctx, m) {
            Some(MENTION_BG)
        } else {
            None
        };
        if let Some(bg) = bg {
            for l in &mut ml {
                let used: usize = l.spans.iter().map(|s| s.content.width()).sum();
                if used < width {
                    l.spans.push(Span::raw(" ".repeat(width - used)));
                }
                l.style = l.style.bg(bg);
            }
        }
        lines.extend(ml);
        ranges.push((m.id, start, lines.len()));
        prev = Some(m);
    }
    if cm.messages.is_empty() && cm.reached_start {
        lines.push(Line::from(Span::styled("No messages yet. Say hi!", dim())));
    }

    // Scrolling (measured in lines up from the bottom).
    let total = lines.len();
    let h = inner.height as usize;
    let newest = cm.messages.last().map(|m| m.id);
    if app.last_view.0 == Some(ch) && app.scroll > 0 && newest != app.last_view.1 && total > app.last_view.2 {
        app.scroll += total - app.last_view.2;
    }
    app.last_view = (Some(ch), newest, total);
    if let Some(sel) = app.msg_sel
        && let Some(&(_, a, b)) = ranges.iter().find(|r| r.0 == sel)
    {
        let end = total - app.scroll.min(total);
        let start = end.saturating_sub(h);
        if b > end {
            app.scroll = total - b;
        } else if a < start {
            app.scroll = total.saturating_sub(a + h);
        }
    }
    app.scroll = app.scroll.min(total.saturating_sub(h));
    let end = total - app.scroll;
    let start = end.saturating_sub(h);
    if start == 0 && !cm.reached_start && !app.is_loading(ch) {
        app.want_history = true;
    }
    let visible: Vec<Line> = lines.drain(start..end).collect();
    let pad = h.saturating_sub(visible.len()) as u16;
    let rect = Rect { y: inner.y + pad, height: inner.height - pad, ..inner };
    f.render_widget(Paragraph::new(visible), rect);
}

fn draw_status(f: &mut Frame, app: &App, st: &Store, area: Rect) {
    let mut left: Vec<Span> = match &app.conn {
        Conn::Online => vec![Span::styled(" ● online", Style::new().fg(Color::Green))],
        Conn::Connecting => vec![Span::styled(" ◌ connecting…", Style::new().fg(Color::Yellow))],
        Conn::Offline(r) => vec![Span::styled(format!(" ○ offline: {r}"), Style::new().fg(Color::Red))],
        Conn::Failed(r) => vec![Span::styled(format!(" ✗ {r}"), Style::new().fg(Color::Red))],
    };
    if let (Conn::Online, Some(me)) = (&app.conn, &st.me) {
        left.push(Span::styled(format!(" as {}", me.username), dim()));
    }
    if let Some(call) = &app.voice {
        let name = st.channels.get(&call.channel).map(|c| st.channel_name(c)).unwrap_or_default();
        let phase = match call.phase {
            VoicePhase::Joining => "joining…",
            VoicePhase::Connecting => "connecting…",
            VoicePhase::Connected => "connected",
        };
        let (mic, mic_style) = if app.voice_deaf {
            ("deafened", Style::new().fg(Color::Red))
        } else if app.voice_muted {
            ("muted", Style::new().fg(Color::Yellow))
        } else if call.self_speaking {
            ("talking", Style::new().fg(Color::Green).add_modifier(Modifier::BOLD))
        } else {
            ("mic on", Style::new().fg(Color::Gray))
        };
        left.push(Span::styled("  │ 🔊 ", dim()));
        left.push(Span::styled(format!("{name} · {phase} · "), Style::new().fg(Color::Cyan)));
        left.push(Span::styled(mic, mic_style));
        left.push(Span::styled(" (m/D/X)", dim()));
    }
    if app.stream.as_ref().is_some_and(|s| s.paused) {
        left.push(Span::styled("  │ ⏸ stream paused (P to resume)", Style::new().fg(Color::Yellow)));
    } else if let Some(s) = &app.stream {
        let (text, style) = match s.phase {
            StreamPhase::Requested => {
                (format!("  │ starting stream ({})…", s.source_name), Style::new().fg(Color::Yellow))
            }
            // With E2EE, video only flows once someone joins the encryption group.
            StreamPhase::Starting => {
                ("  │ 🔴 LIVE · waiting for viewers (S to stop)".to_string(), Style::new().fg(Color::Red))
            }
            StreamPhase::Live => (
                format!("  │ 🔴 LIVE · {} watching (S to stop)", s.viewers),
                Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
        };
        let text = match &s.audio_name {
            Some(a) => text.replacen(" (S to stop)", &format!(" · 🔊 {a} (S to stop)"), 1),
            None => text,
        };
        left.push(Span::styled(text, style));
    }
    if let Some(w) = &app.watching {
        let text = match (w.phase, w.size) {
            (WatchPhase::Requested, _) => format!("  │ ▶ joining {}'s stream…", w.name),
            (WatchPhase::Connecting, _) | (_, None) => format!("  │ ▶ {}'s stream · waiting for the picture…", w.name),
            (WatchPhase::Watching, Some((ww, hh))) if w.paused => {
                format!("  │ ▶ {}'s stream · paused · {ww}×{hh} (W to stop)", w.name)
            }
            (WatchPhase::Watching, Some((ww, hh))) => format!("  │ ▶ watching {} · {ww}×{hh} (W to stop)", w.name),
        };
        left.push(Span::styled(text, Style::new().fg(Color::Magenta)));
    }
    if app.confirm_delete.is_some() {
        left.push(Span::styled(
            "  Delete this message? y / n",
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        ));
    } else if let Some((msg, is_err)) = app.status_text() {
        let style = if is_err { Style::new().fg(Color::Red) } else { Style::new().fg(Color::White) };
        left.push(Span::styled(format!("  {msg}"), style));
    }
    let hints = match app.focus {
        Focus::Guilds | Focus::Channels => "j/k move · Enter open · Ctrl+K jump · , settings · ? help · q quit ",
        Focus::Messages => "r reply · e edit · d delete · o open link · Esc back ",
        Focus::Input => "Enter send · Alt+Enter newline · Esc back · Tab pane ",
    };
    let left_w: usize = left.iter().map(|s| s.content.width()).sum();
    let [l, r] = Layout::horizontal([Constraint::Min(10), Constraint::Length(hints.width() as u16)]).areas(area);
    f.render_widget(Paragraph::new(Line::from(left)), l);
    if left_w + hints.width() < area.width as usize {
        f.render_widget(Paragraph::new(Span::styled(hints, dim())).alignment(Alignment::Right), r);
    }
}

fn draw_help(f: &mut Frame, area: Rect) {
    let keys: &[(&str, &str)] = &[
        ("Ctrl+K", "jump to a channel, DM or server"),
        (",", "settings (mic, devices, notifications…)"),
        ("Tab / Shift+Tab", "next / previous pane"),
        ("h j k l, arrows", "move; h/l switch panes"),
        ("Enter", "open server / channel, send message"),
        ("i", "start typing"),
        ("Esc", "stop typing, cancel reply/edit, deselect"),
        ("g / G", "top / bottom of list or messages"),
        ("PgUp/PgDn, Ctrl+U/D", "scroll messages"),
        ("", ""),
        ("In messages:", ""),
        ("k / j", "select older / newer message"),
        ("r", "reply to selected message"),
        ("e", "edit selected (your own)"),
        ("d", "delete selected (asks first)"),
        ("o", "open link or attachment in browser"),
        ("", ""),
        ("While typing:", ""),
        ("Alt+Enter, Ctrl+J", "new line"),
        ("Up (empty box)", "edit your last message"),
        ("Ctrl+W / Ctrl+U", "delete word / clear"),
        ("", ""),
        ("In voice:", ""),
        ("Enter on 🔊 channel", "join voice (and open its chat)"),
        ("m / D", "mute / deafen"),
        ("X", "leave voice"),
        ("S", "share your screen (Go Live, with sound) / stop"),
        ("P", "pause / resume the stream"),
        ("Enter on a LIVE person", "watch their stream (in a window)"),
        ("W", "stop watching"),
        ("V", "show / hide the stream inside chinwag"),
        ("", ""),
        ("q, Ctrl+C", "quit"),
    ];
    let lines: Vec<Line> = keys
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:<22}"), Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
                Span::raw(*d),
            ])
        })
        .collect();
    let h = (lines.len() as u16 + 2).min(area.height);
    let w = 66.min(area.width);
    let [v] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
    let [rect] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(v);
    f.render_widget(Clear, rect);
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .title(" Keys · press any key to close ")
                .border_style(Style::new().fg(Color::Cyan)),
        ),
        rect,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use chinwag_core::model::{Message, Ready};
    use chinwag_core::{Client, ClientProperties, Http, Id};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;

    const READY: &str = include_str!("../../chinwag-core/tests/fixtures/ready.json");
    const MESSAGES: &str = include_str!("../../chinwag-core/tests/fixtures/messages.json");

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..h {
            let mut skip = 0;
            for x in 0..w {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                skip = sym.width().saturating_sub(1);
                out.push_str(sym);
            }
            out.push('\n');
        }
        out
    }

    fn app() -> App {
        let http = Http::new("test".into(), Arc::new(ClientProperties::new(0))).unwrap();
        let client = Client::offline(http);
        {
            let mut st = client.store_mut();
            let ready: Ready = serde_json::from_str(READY).unwrap();
            st.load_ready(ready);
            let msgs: Vec<Message> = serde_json::from_str(MESSAGES).unwrap();
            st.insert_history(Id(3001), msgs, 50);
        }
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(client, crate::config::Config::in_memory(), false, tx);
        app.conn = Conn::Online;
        app
    }

    #[tokio::test]
    async fn renders_guild_channels_and_messages() {
        let mut app = app();
        app.guild_idx = 1;
        app.open = Some(Id(3001));
        app.focus = Focus::Input;
        app.input.set("draft text");
        let s = screen(&mut app, 120, 32);
        println!("{s}");
        assert!(s.contains("Test Guild"));
        assert!(s.contains("# general"));
        assert!(s.contains("# rules"));
        assert!(!s.contains("secret"), "hidden channel must not be listed");
        assert!(!s.contains("mods-only"));
        assert!(s.contains("Alice"));
        assert!(s.contains("hello world @Tester see #rules :) :pog:"));
        assert!(s.contains("╭─ @Alice: hello **world**"));
        assert!(s.contains("📎 cat.png (200 KB)"));
        assert!(s.contains("(edited)"));
        assert!(s.contains("fn main() {}"));
        assert!(s.contains("draft text"));
        assert!(s.contains("online as tester"));
        assert!(s.contains("This is the beginning of #general."));
    }

    #[tokio::test]
    async fn renders_dm_list_and_help() {
        let mut app = app();
        app.guild_idx = 0;
        app.focus = Focus::Channels;
        let s = screen(&mut app, 90, 24);
        println!("{s}");
        assert!(s.contains("@ Alice, bob"));
        assert!(s.contains("Welcome to chinwag"));
        app.show_help = true;
        let s = screen(&mut app, 90, 30);
        assert!(s.contains("reply to selected message"));
    }

    #[tokio::test]
    async fn renders_quick_switcher() {
        let mut app = app();
        let mut sw =
            crate::app::Switcher { query: crate::input::LineEditor::default(), selected: 0, items: Vec::new() };
        sw.query.set("gen");
        sw.items = crate::app::switch_results(&app.client.store(), "gen");
        app.switcher = Some(sw);
        let s = screen(&mut app, 100, 30);
        println!("{s}");
        assert!(s.contains("Jump to"));
        assert!(s.contains("> gen"));
        assert!(s.contains("# general"));
        assert!(s.contains("Test Guild"));
    }

    #[tokio::test]
    async fn renders_settings() {
        let mut app = app();
        let dev = |id: &str, name: &str| chinwag_voice::DeviceInfo { id: id.into(), name: name.into() };
        let mut view = crate::settings::SettingsView::new(vec![dev("pw:mic", "USB Mic")], vec![]);
        app.config.settings.voice.input_device = Some("pw:mic".into());
        view.selected = 1;
        app.settings = Some(view);
        let s = screen(&mut app, 100, 40);
        println!("{s}");
        assert!(s.contains("Settings"));
        assert!(s.contains("Mic sensitivity"));
        assert!(s.contains("-50 dB"));
        assert!(s.contains("› Microphone"));
        assert!(s.contains("◂ USB Mic ▸"));
        assert!(s.contains("ID: pw:mic"));
        assert!(s.contains("Select this row to test your microphone"));
        assert!(s.contains("Stream quality"));
        assert!(s.contains("720p30"));
        assert!(s.contains("Show message text"));
        assert!(s.contains("(not saved)"));
        // A tiny terminal keeps the selection on screen.
        app.settings.as_mut().unwrap().selected = Key::ALL.len() - 1;
        let s = screen(&mut app, 50, 10);
        assert!(s.contains("› Show message text"), "{s}");
    }

    #[tokio::test]
    async fn renders_audio_picker() {
        use crate::app::AudioChoice;
        let mut app = app();
        app.audio_picker = Some(AudioPicker {
            items: vec![
                (AudioChoice::None, "no sound".into()),
                (AudioChoice::Desktop, "everything you hear, except this call".into()),
                (AudioChoice::App("Firefox".into()), "only this app's sound".into()),
            ],
            selected: 2,
            loading: true,
            error: None,
        });
        let s = screen(&mut app, 100, 30);
        println!("{s}");
        assert!(s.contains("Share your screen"));
        assert!(s.contains("Screen only  no sound"));
        assert!(s.contains("Screen + all desktop audio"));
        assert!(s.contains("› Screen + Firefox"));
        assert!(s.contains("Looking for apps playing audio"));
    }

    #[tokio::test]
    async fn renders_inline_stream_with_halfblocks() {
        let mut app = app();
        app.guild_idx = 1;
        app.open = Some(Id(3001));
        app.watching = Some(crate::app::Watching::for_test("Alice", true));
        let s = screen(&mut app, 120, 40);
        println!("{s}");
        assert!(s.contains("▶ Alice · V hide · W stop"));
        assert!(s.contains("Waiting for the picture…"));
        assert!(s.contains("hello world"), "messages still show below");
    }

    #[test]
    fn meter_marks_threshold() {
        let l = meter_line(-50.0, true, -50.0, 20, true);
        let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.starts_with("▕██████████┃"), "{text}");
        assert!(text.ends_with("talking"));
        let quiet: String =
            meter_line(-200.0, false, -30.0, 10, false).spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(quiet.contains("-∞ dB") && quiet.ends_with("quiet"), "{quiet}");
    }

    #[tokio::test]
    async fn tiny_terminal_does_not_panic() {
        let mut app = app();
        app.guild_idx = 1;
        app.open = Some(Id(3001));
        for (w, h) in [(20, 5), (40, 8), (60, 10), (1, 1)] {
            let _ = screen(&mut app, w, h);
        }
        app.settings = Some(crate::settings::SettingsView::new(vec![], vec![]));
        for (w, h) in [(20, 5), (40, 8), (60, 10), (1, 1), (3, 3)] {
            let _ = screen(&mut app, w, h);
        }
    }
}
