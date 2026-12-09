//! The login screen: QR-code login by default, token paste as a fallback.

use anyhow::Result;
use chinwag_core::ClientProperties;
use chinwag_core::remote_auth::{RemoteAuth, RemoteAuthEvent};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use qrcode::{EcLevel, QrCode};
use ratatui::DefaultTerminal;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Expired codes are replaced automatically this many times in a row.
const MAX_AUTO_REFRESH: u32 = 10;
/// Light margin around the code, in modules.
const QUIET_ZONE: i32 = 2;

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [v] = Layout::vertical([Constraint::Length(h.min(area.height))]).flex(Flex::Center).areas(area);
    let [r] = Layout::horizontal([Constraint::Length(w.min(area.width))]).flex(Flex::Center).areas(v);
    r
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Draws a one-line message in the middle of the screen.
pub fn splash(terminal: &mut DefaultTerminal, msg: &str) -> Result<()> {
    terminal.draw(|f| {
        let area = centered(f.area(), msg.len() as u16 + 6, 3);
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(msg).block(Block::bordered().border_type(BorderType::Rounded).title(" chinwag ")),
            area,
        );
    })?;
    Ok(())
}

/// Renders a QR code with half-block characters (two modules per cell),
/// using explicit black and white so it scans on any terminal theme.
pub fn qr_lines(data: &str) -> Option<Vec<Line<'static>>> {
    let code = QrCode::with_error_correction_level(data.as_bytes(), EcLevel::L).ok()?;
    let w = code.width() as i32;
    let dark =
        |x: i32, y: i32| x >= 0 && y >= 0 && x < w && y < w && code[(x as usize, y as usize)] == qrcode::Color::Dark;
    let black = Color::Rgb(0, 0, 0);
    let white = Color::Rgb(255, 255, 255);
    let mut lines = Vec::new();
    let mut y = -QUIET_ZONE;
    while y < w + QUIET_ZONE {
        let spans: Vec<Span<'static>> = (-QUIET_ZONE..w + QUIET_ZONE)
            .map(|x| {
                let fg = if dark(x, y) { black } else { white };
                let bg = if dark(x, y + 1) { black } else { white };
                Span::styled("▀", Style::new().fg(fg).bg(bg))
            })
            .collect();
        lines.push(Line::from(spans));
        y += 2;
    }
    Some(lines)
}

/// What the user ended up logging in with.
pub struct Login {
    pub token: String,
    pub via_qr: bool,
}

enum Qr {
    Connecting,
    Code(Vec<Line<'static>>),
    Scanned(String),
    Problem(String),
}

struct State {
    token_mode: bool,
    token: String,
    qr: Qr,
    error: Option<String>,
    session: Option<(RemoteAuth, mpsc::UnboundedReceiver<RemoteAuthEvent>)>,
    refreshes: u32,
    props: Arc<ClientProperties>,
}

impl State {
    fn start_qr(&mut self) {
        self.session = Some(RemoteAuth::start(self.props.clone()));
        self.qr = Qr::Connecting;
    }

    fn stop_qr(&mut self) {
        self.session = None;
    }
}

/// Shows the login screen. Returns `None` if the user quits.
pub async fn prompt(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    props: Arc<ClientProperties>,
    error: Option<String>,
    token_mode: bool,
) -> Result<Option<Login>> {
    let mut st =
        State { token_mode, token: String::new(), qr: Qr::Connecting, error, session: None, refreshes: 0, props };
    if !st.token_mode {
        st.start_qr();
    }
    loop {
        terminal.draw(|f| draw(f, &st))?;
        let ra_event = async {
            match st.session.as_mut() {
                Some((_, rx)) => rx.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            ev = events.next() => {
                let Some(ev) = ev else { return Ok(None) };
                if let Some(done) = on_terminal(&mut st, ev?) {
                    return Ok(done);
                }
            }
            Some(ev) = ra_event => {
                match ev {
                    RemoteAuthEvent::Qr(url) => {
                        st.qr = match qr_lines(&url) {
                            Some(lines) => Qr::Code(lines),
                            None => Qr::Problem("Could not draw the QR code.".into()),
                        };
                    }
                    RemoteAuthEvent::Scanned(u) => st.qr = Qr::Scanned(u.username),
                    RemoteAuthEvent::Token(token) => {
                        st.stop_qr();
                        return Ok(Some(Login { token, via_qr: true }));
                    }
                    RemoteAuthEvent::Cancelled => {
                        st.stop_qr();
                        st.qr = Qr::Problem("The login was declined on the phone. Press r for a new code.".into());
                    }
                    RemoteAuthEvent::Expired if st.refreshes < MAX_AUTO_REFRESH => {
                        st.refreshes += 1;
                        st.start_qr();
                    }
                    RemoteAuthEvent::Expired => {
                        st.stop_qr();
                        st.qr = Qr::Problem("The code expired. Press r for a new one.".into());
                    }
                    RemoteAuthEvent::Failed(msg) => {
                        st.stop_qr();
                        st.qr = Qr::Problem(format!("{msg} Press r to try again."));
                    }
                }
            }
        }
    }
}

/// Handles a key or paste; returns `Some` when the screen should close.
fn on_terminal(st: &mut State, ev: Event) -> Option<Option<Login>> {
    match ev {
        Event::Paste(s) => {
            if !st.token_mode {
                st.token_mode = true;
                st.stop_qr();
            }
            st.token.push_str(s.trim());
        }
        Event::Key(k) if k.kind == KeyEventKind::Press => {
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl && k.code == KeyCode::Char('c') {
                return Some(None);
            }
            if st.token_mode {
                match k.code {
                    KeyCode::Esc => {
                        st.token_mode = false;
                        st.refreshes = 0;
                        st.start_qr();
                    }
                    KeyCode::Char('u') if ctrl => st.token.clear(),
                    KeyCode::Char(c) if !ctrl => st.token.push(c),
                    KeyCode::Backspace => {
                        st.token.pop();
                    }
                    KeyCode::Enter => {
                        let t = st.token.trim().trim_matches('"').trim().to_string();
                        if t.is_empty() {
                            st.error = Some("The token is empty.".into());
                        } else {
                            return Some(Some(Login { token: t, via_qr: false }));
                        }
                    }
                    _ => {}
                }
            } else {
                match k.code {
                    KeyCode::Esc | KeyCode::Char('q') => return Some(None),
                    KeyCode::Char('t') => {
                        st.token_mode = true;
                        st.stop_qr();
                    }
                    KeyCode::Char('r') => {
                        st.refreshes = 0;
                        st.error = None;
                        st.start_qr();
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    None
}

fn warning() -> Line<'static> {
    Line::from(Span::styled(
        "Third-party clients break Discord's Terms of Service; accounts can be banned. A secondary account is safest.",
        Style::new().fg(Color::Yellow),
    ))
}

fn draw(f: &mut Frame, st: &State) {
    if st.token_mode {
        draw_token(f, st);
    } else {
        draw_qr(f, st);
    }
}

fn draw_qr(f: &mut Frame, st: &State) {
    let (qr_w, qr_h) = match &st.qr {
        Qr::Code(lines) => (lines[0].spans.len() as u16, lines.len() as u16),
        _ => (37, 19),
    };
    let text_w: u16 = 40;
    let area = centered(f.area(), qr_w + text_w + 5, qr_h + 2);
    f.render_widget(Clear, area);
    let block = Block::bordered().border_type(BorderType::Rounded).title(" chinwag · log in ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let fits = inner.width >= qr_w + 20 && inner.height >= qr_h;
    let [left, _, right] = if fits {
        Layout::horizontal([Constraint::Length(qr_w), Constraint::Length(2), Constraint::Min(10)]).areas(inner)
    } else {
        [Rect::default(), Rect::default(), inner]
    };

    // Left: the code, or what replaced it.
    let placeholder = |text: String, style: Style| {
        Paragraph::new(vec![Line::from(""), Line::from(Span::styled(text, style))])
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true })
    };
    if fits {
        match &st.qr {
            Qr::Code(lines) => f.render_widget(Paragraph::new(lines.clone()), left),
            Qr::Connecting => f.render_widget(placeholder("Getting a code…".into(), dim()), left),
            Qr::Scanned(name) => f.render_widget(
                placeholder(format!("✓ Scanned by {name}"), Style::new().fg(Color::Green).add_modifier(Modifier::BOLD)),
                left,
            ),
            Qr::Problem(_) => f.render_widget(placeholder("No code".into(), dim()), left),
        }
    }

    // Right: instructions and status.
    let bold = Style::new().add_modifier(Modifier::BOLD);
    let mut lines = vec![
        Line::from(Span::styled("Log in with your phone", bold)),
        Line::from(""),
        Line::from("1. Open Discord on your phone."),
        Line::from("2. Open Settings and tap Scan QR Code."),
        Line::from("3. Point the camera at the code."),
        Line::from(""),
    ];
    if !fits {
        lines.push(Line::from(Span::styled(
            format!("Make the terminal at least {}×{} to show the code.", qr_w + 25, qr_h + 2),
            Style::new().fg(Color::Yellow),
        )));
        lines.push(Line::from(""));
    }
    if let Some(e) = &st.error {
        lines.push(Line::from(Span::styled(e.clone(), Style::new().fg(Color::Red))));
    }
    lines.push(match &st.qr {
        Qr::Connecting => Line::from(Span::styled("Connecting to Discord…", dim())),
        Qr::Code(_) => Line::from(Span::styled("Waiting for you to scan…", dim())),
        Qr::Scanned(name) => Line::from(Span::styled(
            format!("Scanned by {name}. Confirm the login on your phone."),
            Style::new().fg(Color::Yellow),
        )),
        Qr::Problem(msg) => Line::from(Span::styled(msg.clone(), Style::new().fg(Color::Red))),
    });
    lines.push(Line::from(""));
    lines.push(warning());
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled("t: paste a token instead · r: new code · Esc: quit", dim())));
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), right);
}

fn draw_token(f: &mut Frame, st: &State) {
    let area = centered(f.area(), 74, 17);
    let count = st.token.chars().count();
    let shown = if st.token.is_empty() {
        Span::styled("(paste with Ctrl+Shift+V)", dim())
    } else {
        Span::raw(format!("{} ({count} chars)", "•".repeat(count.min(48))))
    };
    let mut lines = vec![
        Line::from("Paste your Discord token and press Enter."),
        Line::from(Span::styled("It is stored in your system keyring, never in a plain file.", dim())),
        Line::from(""),
        warning(),
        Line::from(""),
        Line::from(vec![Span::styled("Token: ", Style::new().add_modifier(Modifier::BOLD)), shown]),
        Line::from(""),
    ];
    if let Some(e) = &st.error {
        lines.push(Line::from(Span::styled(e.clone(), Style::new().fg(Color::Red))));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled("Enter: log in · Ctrl+U: clear · Esc: back to the QR code", dim())));
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().border_type(BorderType::Rounded).title(" chinwag · log in with a token ")),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_code_fits_a_normal_terminal() {
        let url = format!("https://discord.com/ra/{}", "A".repeat(43));
        let lines = qr_lines(&url).unwrap();
        let w = lines[0].spans.len();
        // Version 4 (33 modules) plus a 2-module margin on each side.
        assert_eq!(w, 37);
        assert_eq!(lines.len(), 19);
        assert!(lines.iter().all(|l| l.spans.len() == w));
    }
}
