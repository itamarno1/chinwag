//! Turns messages into wrapped, styled terminal lines.

use chinwag_core::Id;
use chinwag_core::model::{LocalState, Message};
use chinwag_core::store::{Guild, Store};
use chrono::{DateTime, Local, TimeZone};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// Width of the "HH:MM " gutter; message bodies are indented by this much.
pub const GUTTER: usize = 6;

const NAME_COLORS: [Color; 7] =
    [Color::Cyan, Color::Green, Color::Yellow, Color::Magenta, Color::LightBlue, Color::LightRed, Color::LightGreen];

pub fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn mention_style() -> Style {
    Style::new().fg(Color::LightBlue).add_modifier(Modifier::BOLD)
}

pub fn local_time(m: &Message) -> DateTime<Local> {
    DateTime::parse_from_rfc3339(&m.timestamp)
        .map(|t| t.with_timezone(&Local))
        .unwrap_or_else(|_| Local.timestamp_millis_opt(m.id.timestamp_ms() as i64).single().unwrap_or_else(Local::now))
}

pub struct Ctx<'a> {
    pub store: &'a Store,
    pub guild: Option<&'a Guild>,
    pub me: Option<Id>,
}

impl Ctx<'_> {
    fn user_name(&self, id: Id, m: &Message) -> String {
        if let Some(u) = m.mentions.iter().find(|u| u.id == id) {
            return u.display_name().to_string();
        }
        self.store.users.get(&id).map_or_else(|| "unknown-user".into(), |u| u.display_name().to_string())
    }

    fn name_color(&self, m: &Message) -> Color {
        match self.store.author_color(m) {
            Some(c) => Color::Rgb((c >> 16) as u8, (c >> 8) as u8, c as u8),
            None => NAME_COLORS[(m.author.id.0 % NAME_COLORS.len() as u64) as usize],
        }
    }
}

// ------------------------------------------------------------- wrapping

/// Greedy word-wrap of styled spans. Every line starts with `indent` spaces.
pub fn wrap(spans: Vec<Span<'static>>, width: usize, indent: usize) -> Vec<Line<'static>> {
    let avail = width.saturating_sub(indent).max(1);
    let mut lines = Vec::new();
    let mut cur: Vec<Span<'static>> = Vec::new();
    let mut col = 0usize;

    let flush = |cur: &mut Vec<Span<'static>>, lines: &mut Vec<Line<'static>>| {
        let mut l = vec![Span::raw(" ".repeat(indent))];
        l.append(cur);
        lines.push(Line::from(l));
    };

    for span in spans {
        let style = span.style;
        // Split into words and single spaces.
        let mut tokens: Vec<String> = Vec::new();
        let mut word = String::new();
        for ch in span.content.chars() {
            if ch == ' ' {
                if !word.is_empty() {
                    tokens.push(std::mem::take(&mut word));
                }
                tokens.push(" ".into());
            } else {
                word.push(ch);
            }
        }
        if !word.is_empty() {
            tokens.push(word);
        }
        for tok in tokens {
            let w: usize = tok.chars().map(|c| c.width().unwrap_or(0)).sum();
            if tok == " " {
                if col + 1 > avail {
                    flush(&mut cur, &mut lines);
                    col = 0;
                } else {
                    cur.push(Span::styled(tok, style));
                    col += 1;
                }
                continue;
            }
            if col + w <= avail {
                cur.push(Span::styled(tok, style));
                col += w;
                continue;
            }
            if w <= avail && col > 0 {
                flush(&mut cur, &mut lines);
                cur.push(Span::styled(tok, style));
                col = w;
                continue;
            }
            // Hard-break a word longer than the line.
            let mut piece = String::new();
            for ch in tok.chars() {
                let cw = ch.width().unwrap_or(0);
                if col + cw > avail {
                    if !piece.is_empty() {
                        cur.push(Span::styled(std::mem::take(&mut piece), style));
                    }
                    flush(&mut cur, &mut lines);
                    col = 0;
                }
                piece.push(ch);
                col += cw;
            }
            if !piece.is_empty() {
                cur.push(Span::styled(piece, style));
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        flush(&mut cur, &mut lines);
    }
    lines
}

// ------------------------------------------------------------- markdown

#[derive(Default, Clone, Copy)]
struct Fmt {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    spoiler: bool,
}

impl Fmt {
    fn style(self, base: Style) -> Style {
        let mut s = base;
        if self.bold {
            s = s.add_modifier(Modifier::BOLD);
        }
        if self.italic {
            s = s.add_modifier(Modifier::ITALIC);
        }
        if self.underline {
            s = s.add_modifier(Modifier::UNDERLINED);
        }
        if self.strike {
            s = s.add_modifier(Modifier::CROSSED_OUT);
        }
        if self.spoiler {
            s = s.bg(Color::DarkGray);
        }
        s
    }
}

/// Parses one line of Discord markdown and `<...>` tokens into spans.
fn inline(line: &str, base: Style, ctx: &Ctx, m: &Message) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut fmt = Fmt::default();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;

    let push_buf = |buf: &mut String, out: &mut Vec<Span<'static>>, fmt: Fmt| {
        if !buf.is_empty() {
            out.push(Span::styled(std::mem::take(buf), fmt.style(base)));
        }
    };
    let rest_has = |from: usize, pat: &str| -> bool { chars[from..].iter().collect::<String>().contains(pat) };

    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        // Escapes
        if c == '\\' && next.is_some_and(|n| "*_~`|<>\\".contains(n)) {
            buf.push(next.unwrap());
            i += 2;
            continue;
        }
        // Inline code
        if c == '`'
            && let Some(end) = chars[i + 1..].iter().position(|&x| x == '`')
        {
            push_buf(&mut buf, &mut out, fmt);
            let code: String = chars[i + 1..i + 1 + end].iter().collect();
            out.push(Span::styled(code, Style::new().fg(Color::LightYellow)));
            i += end + 2;
            continue;
        }
        // Two-char toggles
        let pair = next.map(|n| (c, n));
        let toggle2 = match pair {
            Some(('*', '*')) => Some(0),
            Some(('_', '_')) => Some(1),
            Some(('~', '~')) => Some(2),
            Some(('|', '|')) => Some(3),
            _ => None,
        };
        if let Some(k) = toggle2 {
            let marker: String = [c, c].iter().collect();
            let on = match k {
                0 => fmt.bold,
                1 => fmt.underline,
                2 => fmt.strike,
                _ => fmt.spoiler,
            };
            if on || rest_has(i + 2, &marker) {
                push_buf(&mut buf, &mut out, fmt);
                match k {
                    0 => fmt.bold = !on,
                    1 => fmt.underline = !on,
                    2 => fmt.strike = !on,
                    _ => fmt.spoiler = !on,
                }
                i += 2;
                continue;
            }
        }
        // Single-char italics: *x* or _x_ at a word boundary
        if c == '*' || c == '_' {
            let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            let opening =
                !fmt.italic && !prev_alnum && next.is_some_and(|n| n != ' ') && rest_has(i + 1, &c.to_string());
            if fmt.italic || opening {
                push_buf(&mut buf, &mut out, fmt);
                fmt.italic = !fmt.italic;
                i += 1;
                continue;
            }
        }
        // <...> tokens: mentions, channels, emoji, timestamps
        if c == '<'
            && let Some(len) = chars[i + 1..].iter().take(80).position(|&x| x == '>')
        {
            let inner: String = chars[i + 1..i + 1 + len].iter().collect();
            if let Some(span) = token(&inner, ctx, m) {
                push_buf(&mut buf, &mut out, fmt);
                out.push(span);
                i += len + 2;
                continue;
            }
        }
        buf.push(c);
        i += 1;
    }
    push_buf(&mut buf, &mut out, fmt);
    out
}

fn token(inner: &str, ctx: &Ctx, m: &Message) -> Option<Span<'static>> {
    if let Some(rest) = inner.strip_prefix("@&") {
        let id: Id = rest.parse().ok()?;
        let role = ctx.guild.and_then(|g| g.roles.get(&id));
        let name = role.map_or("unknown-role".to_string(), |r| r.name.clone());
        let mut style = mention_style();
        if let Some(r) = role.filter(|r| r.color != 0) {
            style = style.fg(Color::Rgb((r.color >> 16) as u8, (r.color >> 8) as u8, r.color as u8));
        }
        return Some(Span::styled(format!("@{name}"), style));
    }
    if let Some(rest) = inner.strip_prefix('@') {
        let id: Id = rest.trim_start_matches('!').parse().ok()?;
        let mut style = mention_style();
        if Some(id) == ctx.me {
            style = style.fg(Color::Yellow);
        }
        return Some(Span::styled(format!("@{}", ctx.user_name(id, m)), style));
    }
    if let Some(rest) = inner.strip_prefix('#') {
        let id: Id = rest.parse().ok()?;
        let name = ctx.store.channels.get(&id).map_or("unknown".to_string(), |c| ctx.store.channel_name(c));
        return Some(Span::styled(format!("#{name}"), mention_style()));
    }
    if inner.starts_with(':') || inner.starts_with("a:") {
        let name = inner.trim_start_matches("a:").trim_start_matches(':').split(':').next()?;
        return Some(Span::styled(format!(":{name}:"), Style::new().fg(Color::Magenta)));
    }
    if let Some(rest) = inner.strip_prefix("t:") {
        let mut parts = rest.split(':');
        let secs: i64 = parts.next()?.parse().ok()?;
        let t = Local.timestamp_opt(secs, 0).single()?;
        let text = match parts.next() {
            Some("t") => t.format("%H:%M").to_string(),
            Some("d") => t.format("%Y-%m-%d").to_string(),
            Some("R") => relative(t),
            _ => t.format("%a %b %-d %Y %H:%M").to_string(),
        };
        return Some(Span::styled(text, Style::new().bg(Color::Rgb(40, 40, 40))));
    }
    None
}

fn relative(t: DateTime<Local>) -> String {
    let d = t.signed_duration_since(Local::now());
    let secs = d.num_seconds();
    let (n, unit) = match secs.abs() {
        s if s < 60 => (s, "second"),
        s if s < 3600 => (s / 60, "minute"),
        s if s < 86_400 => (s / 3600, "hour"),
        s if s < 2_592_000 => (s / 86_400, "day"),
        s if s < 31_536_000 => (s / 2_592_000, "month"),
        s => (s / 31_536_000, "year"),
    };
    let plural = if n == 1 { "" } else { "s" };
    if secs >= 0 { format!("in {n} {unit}{plural}") } else { format!("{n} {unit}{plural} ago") }
}

/// Renders message content (multi-line markdown) into wrapped lines.
pub fn content_lines(text: &str, ctx: &Ctx, m: &Message, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code = false;
    let code = Style::new().fg(Color::LightYellow);
    for raw in text.split('\n') {
        if raw.trim_start().starts_with("```") {
            in_code = !in_code;
            // Show the language tag dimly when opening a block.
            let lang = raw.trim_start().trim_start_matches("```").trim();
            if in_code && !lang.is_empty() {
                lines.extend(wrap(vec![Span::styled(format!("[{lang}]"), dim())], width, GUTTER));
            }
            // Text after a closing fence on the same line is rare; ignore it.
            continue;
        }
        if in_code {
            lines.extend(wrap(vec![Span::styled(raw.replace('\t', "    "), code)], width, GUTTER + 1));
            continue;
        }
        let (prefix, body, base): (Option<Span<'static>>, &str, Style) =
            if let Some(b) = raw.strip_prefix("> ").or_else(|| raw.strip_prefix(">>> ")) {
                (Some(Span::styled("▎ ", dim())), b, Style::new())
            } else if let Some(b) = raw.strip_prefix("-# ") {
                (None, b, dim())
            } else if let Some(b) = raw.strip_prefix("### ").or(raw.strip_prefix("## ")).or(raw.strip_prefix("# ")) {
                (None, b, Style::new().add_modifier(Modifier::BOLD))
            } else {
                (None, raw, Style::new())
            };
        let mut spans: Vec<Span<'static>> = prefix.into_iter().collect();
        spans.extend(inline(body, base, ctx, m));
        lines.extend(wrap(spans, width, GUTTER));
    }
    lines
}

fn system_text(m: &Message, ctx: &Ctx) -> Option<String> {
    let who = ctx.store.author_name(m);
    Some(match m.kind {
        0 | 19 | 20 | 23 => return None,
        1 => format!("{who} added someone to the group"),
        2 => format!("{who} left or removed someone from the group"),
        3 => format!("{who} started a call"),
        4 => format!("{who} changed the channel name: {}", m.content),
        5 => format!("{who} changed the channel icon"),
        6 => format!("{who} pinned a message"),
        7 => format!("{who} joined the server"),
        8..=11 => format!("{who} boosted the server"),
        12 => format!("{who} followed a channel"),
        18 => format!("{who} started a thread: {}", m.content),
        21 => format!("{who} started a thread"),
        46 => "A poll has ended".to_string(),
        _ if !m.content.is_empty() => return None,
        k => format!("[system message type {k}]"),
    })
}

fn human_size(n: u64) -> String {
    let n = n as f64;
    if n >= 1_048_576.0 {
        format!("{:.1} MB", n / 1_048_576.0)
    } else if n >= 1024.0 {
        format!("{:.0} KB", n / 1024.0)
    } else {
        format!("{n} B")
    }
}

/// All lines for one message.
pub fn message_lines(ctx: &Ctx, m: &Message, width: usize, header: bool) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let name_style = Style::new().fg(ctx.name_color(m)).add_modifier(Modifier::BOLD);

    if let Some(text) = system_text(m, ctx) {
        let t = local_time(m).format("%H:%M ").to_string();
        let spans =
            vec![Span::styled(t, dim()), Span::styled(format!("→ {text}"), dim().add_modifier(Modifier::ITALIC))];
        lines.extend(wrap(spans, width, 0));
        return lines;
    }

    // Reply preview
    if m.kind == 19 || m.referenced_message.is_some() {
        let preview = match &m.referenced_message {
            Some(r) => {
                let name = ctx.store.author_name(r);
                let mut snippet: String = r.content.replace('\n', " ");
                if snippet.is_empty() && !r.attachments.is_empty() {
                    snippet = "[attachment]".into();
                }
                format!("╭─ @{name}: {snippet}")
            }
            None => "╭─ original message was deleted".into(),
        };
        let max = width.saturating_sub(GUTTER + 1);
        let truncated: String = {
            let mut w = 0;
            preview
                .chars()
                .take_while(|c| {
                    w += c.width().unwrap_or(0);
                    w <= max
                })
                .collect()
        };
        lines.push(Line::from(vec![Span::raw(" ".repeat(GUTTER - 2)), Span::styled(truncated, dim())]));
    }

    if header {
        let mut spans = vec![
            Span::styled(local_time(m).format("%H:%M ").to_string(), dim()),
            Span::styled(ctx.store.author_name(m), name_style),
        ];
        if m.author.bot {
            spans.push(Span::styled(" BOT", Style::new().fg(Color::LightBlue)));
        }
        lines.extend(wrap(spans, width, 0));
    }

    let mut body = content_lines(&m.content, ctx, m, width);
    if m.content.is_empty() {
        body.clear();
    }
    match m.local {
        LocalState::Sending => {
            for l in &mut body {
                l.style = l.style.patch(dim());
            }
        }
        LocalState::Failed => {
            body.extend(wrap(vec![Span::styled("✗ failed to send", Style::new().fg(Color::Red))], width, GUTTER))
        }
        LocalState::Delivered => {}
    }
    if m.edited_timestamp.is_some() {
        match body.last_mut() {
            Some(l) => l.spans.push(Span::styled(" (edited)", dim())),
            None => body.push(Line::from(vec![Span::raw(" ".repeat(GUTTER)), Span::styled("(edited)", dim())])),
        }
    }
    lines.extend(body);

    for a in &m.attachments {
        lines.extend(wrap(
            vec![Span::styled(format!("📎 {} ({})", a.filename, human_size(a.size)), Style::new().fg(Color::Cyan))],
            width,
            GUTTER,
        ));
        lines.extend(wrap(vec![Span::styled(a.url.clone(), dim())], width, GUTTER));
    }
    for s in &m.sticker_items {
        lines.extend(wrap(vec![Span::styled(format!("[sticker: {}]", s.name), dim())], width, GUTTER));
    }
    let bar = || Span::styled("▎ ", Style::new().fg(Color::DarkGray));
    for e in &m.embeds {
        let mut emb: Vec<Vec<Span<'static>>> = Vec::new();
        if let Some(a) = &e.author {
            emb.push(vec![bar(), Span::styled(a.name.clone(), dim())]);
        }
        if let Some(t) = &e.title {
            emb.push(vec![bar(), Span::styled(t.clone(), Style::new().add_modifier(Modifier::BOLD))]);
        }
        if let Some(d) = &e.description {
            for l in d.lines().take(8) {
                let mut s = vec![bar()];
                s.extend(inline(l, Style::new(), ctx, m));
                emb.push(s);
            }
        }
        for f in e.fields.iter().take(6) {
            emb.push(vec![
                bar(),
                Span::styled(format!("{}: ", f.name), Style::new().add_modifier(Modifier::BOLD)),
                Span::raw(f.value.replace('\n', " ")),
            ]);
        }
        let only_link = emb.is_empty() && e.url.is_some();
        if only_link || (e.title.is_none() && e.description.is_none()) {
            continue; // bare link previews add nothing in a terminal
        }
        for s in emb {
            lines.extend(wrap(s, width, GUTTER));
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(Span::raw("")));
    }
    lines
}

/// Whether a message should start a new visual group (show name + time).
pub fn starts_group(prev: Option<&Message>, m: &Message) -> bool {
    let Some(p) = prev else { return true };
    if p.author.id != m.author.id || m.referenced_message.is_some() || !matches!(p.kind, 0 | 19) {
        return true;
    }
    let gap = m.id.timestamp_ms().saturating_sub(p.id.timestamp_ms());
    gap > 7 * 60 * 1000 || local_time(p).date_naive() != local_time(m).date_naive()
}

/// Whether a message pings the current user (for highlighting).
pub fn mentions_me(ctx: &Ctx, m: &Message) -> bool {
    let Some(me) = ctx.me else { return false };
    m.author.id != me
        && (m.mentions.iter().any(|u| u.id == me)
            || m.mention_everyone
            || ctx.guild.is_some_and(|g| m.mention_roles.iter().any(|r| g.my_roles.contains(r))))
}
