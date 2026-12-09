//! The token prompt shown when no valid token is stored.

use anyhow::Result;
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::DefaultTerminal;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let [v] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
    let [r] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(v);
    r
}

/// Draws a one-line message in the middle of the screen.
pub fn splash(terminal: &mut DefaultTerminal, msg: &str) -> Result<()> {
    terminal.draw(|f| {
        let area = centered(f.area(), (msg.len() as u16 + 6).min(f.area().width), 3);
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(msg).block(Block::bordered().border_type(BorderType::Rounded).title(" chinwag ")),
            area,
        );
    })?;
    Ok(())
}

/// Asks for a token. Returns `None` if the user quits.
pub async fn prompt(
    terminal: &mut DefaultTerminal,
    events: &mut EventStream,
    error: Option<String>,
) -> Result<Option<String>> {
    let mut token = String::new();
    let mut error = error;
    loop {
        terminal.draw(|f| {
            let area = centered(f.area(), 74.min(f.area().width), 17.min(f.area().height));
            let dots = "•".repeat(token.chars().count().min(48));
            let shown = if token.is_empty() {
                Span::styled("(paste with Ctrl+Shift+V)", Style::new().fg(Color::DarkGray))
            } else {
                Span::raw(format!("{dots} ({} chars)", token.chars().count()))
            };
            let mut lines = vec![
                Line::from("Paste your Discord token and press Enter."),
                Line::from(Span::styled(
                    "It is stored in your system keyring, never in a plain file.",
                    Style::new().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    "Warning: third-party clients break Discord's Terms of Service and accounts can be banned. Use a secondary account if you can.",
                    Style::new().fg(Color::Yellow),
                )),
                Line::from(""),
                Line::from(vec![Span::styled("Token: ", Style::new().add_modifier(Modifier::BOLD)), shown]),
                Line::from(""),
            ];
            if let Some(e) = &error {
                lines.push(Line::from(Span::styled(e.clone(), Style::new().fg(Color::Red))));
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                "Enter: log in   Ctrl+U: clear   Esc: quit",
                Style::new().fg(Color::DarkGray),
            )));
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(Block::bordered().border_type(BorderType::Rounded).title(" chinwag · log in ")),
                area,
            );
        })?;

        let Some(ev) = events.next().await else { return Ok(None) };
        match ev? {
            Event::Paste(s) => token.push_str(s.trim()),
            Event::Key(k) if k.kind == KeyEventKind::Press => {
                let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                match k.code {
                    KeyCode::Esc => return Ok(None),
                    KeyCode::Char('c') if ctrl => return Ok(None),
                    KeyCode::Char('u') if ctrl => token.clear(),
                    KeyCode::Char(c) if !ctrl => token.push(c),
                    KeyCode::Backspace => {
                        token.pop();
                    }
                    KeyCode::Enter => {
                        let t = token.trim().trim_matches('"').trim().to_string();
                        if t.is_empty() {
                            error = Some("The token is empty.".into());
                        } else {
                            return Ok(Some(t));
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
