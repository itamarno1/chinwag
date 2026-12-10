//! chinwag: a lightweight, open-source terminal client for Discord.

mod app;
mod auth;
mod config;
mod fuzzy;
mod graphics;
mod input;
mod login;
mod notify;
mod render;
mod settings;
mod ui;
mod video_window;

use anyhow::{Context, Result};
use chinwag_core::{Client, ClientProperties, Error as CoreError, Event, Http};
use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, EnableBracketedPaste, EnableFocusChange, EventStream,
};
use crossterm::execute;
use std::sync::Arc;
use std::time::Duration;

const HELP: &str = "\
chinwag - a lightweight terminal client for Discord

USAGE:
    chinwag              start the client
    chinwag --login      log in again (QR code or token), e.g. to switch accounts
    chinwag --check      connect without the UI and print a short summary
    chinwag --logout     remove the saved token from the keyring
    chinwag --version    print the version

SETTINGS:
    Press , in chinwag, or edit ~/.config/chinwag/config.toml.

ENVIRONMENT:
    CHINWAG_CONFIG         use another config file
    CHINWAG_NOTIFICATIONS  set to 0 to turn off desktop notifications (overrides the config)
    CHINWAG_STREAM_QUALITY screen share quality, e.g. 1080p60 (overrides the config)
    CHINWAG_TOKEN          use this token instead of the keyring (not saved)
    CHINWAG_BUILD_NUMBER   override the Discord client build number
    CHINWAG_STREAM_SOURCE  set to test to stream a test pattern instead
    RUST_LOG               log filter, e.g. chinwag=debug (default: info)

Logs are written to ~/.local/state/chinwag/chinwag.log.
";

fn log_dir() -> std::path::PathBuf {
    dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("chinwag")
}

fn init_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let dir = log_dir();
    std::fs::create_dir_all(&dir).ok()?;
    let appender = tracing_appender::rolling::never(&dir, "chinwag.log");
    let (writer, guard) = tracing_appender::non_blocking(appender);
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        // songbird warns about every undecryptable RTCP (statistics) packet,
        // about once a second during calls, and zbus about harmless portal
        // property caching; keep their real errors.
        .unwrap_or_else(|_| {
            tracing_subscriber::EnvFilter::new("info,songbird::driver::tasks::udp_rx=error,zbus::proxy=error")
        });
    tracing_subscriber::fmt().with_writer(writer).with_ansi(false).with_env_filter(filter).init();
    Some(guard)
}

#[tokio::main]
async fn main() -> Result<()> {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("-h" | "--help") => {
            print!("{HELP}");
            return Ok(());
        }
        Some("-V" | "--version") => {
            println!("chinwag {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--logout") => {
            auth::delete_token().await?;
            println!("Saved token removed.");
            return Ok(());
        }
        Some("--login") => {}
        Some("--check") => {
            let _guard = init_logging();
            return check().await;
        }
        Some(other) => {
            eprintln!("Unknown argument: {other}\n\n{HELP}");
            std::process::exit(2);
        }
        None => {}
    }
    let _guard = init_logging();
    tracing::info!("chinwag {} starting", env!("CARGO_PKG_VERSION"));

    // C libraries (OpenH264, ALSA) sometimes print to stderr, which would
    // scribble over the UI. Send it to the log file instead while the UI runs.
    redirect_stderr_to_log();
    let mut terminal = ratatui::init();
    // Ask once (in raw mode, before input is read) how to draw pictures.
    // Terminals that don't know the question may print it: start clean.
    graphics::detect();
    let _ = execute!(std::io::stdout(), crossterm::terminal::Clear(crossterm::terminal::ClearType::All));
    // ratatui's hook restores the terminal; only do that for the UI thread.
    // Panics elsewhere (background tasks) are logged instead of drawn over the UI.
    let ui_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        if std::thread::current().name() == Some("main") {
            restore_stderr();
            ui_hook(info);
        }
    }));
    let _ = execute!(std::io::stdout(), EnableBracketedPaste, EnableFocusChange);
    let result = run(&mut terminal).await;
    let _ = execute!(std::io::stdout(), DisableBracketedPaste, DisableFocusChange);
    ratatui::restore();
    restore_stderr();
    if let Err(e) = &result {
        tracing::error!("{e:#}");
    }
    result
}

/// The terminal's original stderr, saved while it points at the log file.
static SAVED_STDERR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

fn redirect_stderr_to_log() {
    use std::os::fd::AsRawFd;
    let path = log_dir().join("chinwag.log");
    if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        // SAFETY: dup/dup2 on valid descriptors; the log stays open via fd 2.
        unsafe {
            let saved = libc::dup(2);
            if saved >= 0 && libc::dup2(file.as_raw_fd(), 2) >= 0 {
                SAVED_STDERR.store(saved, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
}

/// Points stderr back at the terminal (before printing errors to the user).
fn restore_stderr() {
    let saved = SAVED_STDERR.swap(-1, std::sync::atomic::Ordering::SeqCst);
    if saved >= 0 {
        // SAFETY: `saved` is a descriptor we duplicated earlier.
        unsafe {
            libc::dup2(saved, 2);
            libc::close(saved);
        }
    }
}

async fn run(terminal: &mut ratatui::DefaultTerminal) -> Result<()> {
    let mut events = EventStream::new();
    login::splash(terminal, "Starting…")?;
    let props = Arc::new(ClientProperties::detect().await);

    let force_login = std::env::args().nth(1).as_deref() == Some("--login");
    let from_env = if force_login { None } else { auth::env_token() };
    let persist = from_env.is_none();
    let mut token = match from_env {
        Some(t) => Some(t),
        None if force_login => None,
        None => auth::load_token().await.unwrap_or_else(|e| {
            tracing::warn!("keyring unavailable: {e:#}");
            None
        }),
    };
    let mut login_error: Option<String> = None;
    let mut entered = false;
    let mut token_mode = false;

    let http = loop {
        if let Some(t) = token.take() {
            login::splash(terminal, "Checking token…")?;
            let http = Http::new(t.clone(), props.clone())?;
            match http.current_user().await {
                Ok(_) => break http,
                Err(CoreError::Unauthorized) => {
                    login_error = Some(if entered {
                        "Discord rejected that login. Try again.".into()
                    } else {
                        "The saved token no longer works. Paste a new one.".into()
                    });
                }
                // Offline or Discord trouble: keep going, the gateway retries.
                Err(e) => {
                    tracing::warn!("could not verify token: {e}");
                    break http;
                }
            }
        }
        match login::prompt(terminal, &mut events, props.clone(), login_error.take(), token_mode).await? {
            Some(login) => {
                token = Some(login.token);
                entered = true;
                token_mode = !login.via_qr;
            }
            None => return Ok(()),
        }
    };

    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (client, client_events) = Client::start(http.clone());
    let config = config::Config::load();
    for w in &config.warnings {
        tracing::warn!("config: {w}");
    }
    let config_warning = config.warnings.first().cloned();
    let mut app = app::App::new(client, config, persist, tx);
    if let Some(w) = config_warning {
        app.error(w);
    }

    if entered
        && persist
        && let Err(e) = auth::save_token(http.token()).await
    {
        app.error(format!("Could not save the token to the keyring: {e:#}"));
    }
    app.run(terminal, &mut events, client_events, rx).await
}

/// Headless connection test: validates the token, waits for READY and loads
/// one page of history. Prints only counts.
async fn check() -> Result<()> {
    let token = match auth::env_token() {
        Some(t) => t,
        None => auth::load_token().await?.context("no saved token; run `chinwag` and log in first")?,
    };
    let props = Arc::new(ClientProperties::detect().await);
    println!("client build number: {}", props.build_number);
    let http = Http::new(token, props)?;
    let me = http.current_user().await.context("token check failed")?;
    println!("token ok: logged in as {}", me.username);

    let (client, mut events) = Client::start(http);
    let deadline = tokio::time::sleep(Duration::from_secs(30));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => anyhow::bail!("timed out waiting for READY"),
            ev = events.recv() => match ev {
                Some(Event::Ready) => break,
                Some(Event::Fatal(m)) => anyhow::bail!("gateway: {m}"),
                Some(Event::Disconnected { reason, .. }) => println!("disconnected: {reason}"),
                Some(_) => {}
                None => anyhow::bail!("gateway task ended"),
            }
        }
    }
    let first_channel = {
        let st = client.store();
        let visible: usize = st.guilds.iter().map(|g| st.visible_channels(g).len()).sum();
        let unread_guilds = st.guilds.iter().filter(|g| st.guild_unread(g).0).count();
        let mentions: u32 = st.guilds.iter().map(|g| st.guild_unread(g).1).sum::<u32>() + st.dm_mentions();
        println!(
            "gateway ok: {} servers, {} visible channels, {} DMs, {} read states, {} cached users",
            st.guilds.len(),
            visible,
            st.private_channels.len(),
            st.read_states.len(),
            st.users.len()
        );
        println!("unread servers: {unread_guilds}, total mentions: {mentions}");
        st.guilds
            .iter()
            .flat_map(|g| st.visible_channels(g).into_iter().filter(|c| c.kind == 0).map(|c| c.id).take(1))
            .next()
            .or_else(|| st.private_channels.first().copied())
    };
    if let Some(ch) = first_channel {
        let n = client.load_history(ch).await.context("loading history")?;
        println!("history ok: fetched {n} messages from one channel");
    }
    // Subscribe to one server like the UI does, then watch live events briefly.
    let first_guild = client.store().guilds.iter().find(|g| !g.unavailable).map(|g| g.id);
    if let Some(g) = first_guild {
        client.subscribe_guild(g);
    }
    let (mut count, mut drops) = (0, 0);
    let watch = tokio::time::sleep(Duration::from_secs(8));
    tokio::pin!(watch);
    loop {
        tokio::select! {
            _ = &mut watch => break,
            ev = events.recv() => match ev {
                Some(Event::Update(_)) => count += 1,
                Some(Event::Disconnected { reason, .. }) => {
                    drops += 1;
                    println!("disconnected: {reason}");
                }
                Some(Event::Fatal(m)) => anyhow::bail!("gateway: {m}"),
                _ => {}
            },
        }
    }
    println!("live events in 8s: {count}, disconnects: {drops}");
    client.shutdown();
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok(())
}
