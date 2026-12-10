//! Desktop notifications through the freedesktop notification service.

use chinwag_core::store::Notification;

/// Escapes text for notification servers that render a markup subset.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Sends a notification and waits for the server to accept it.
fn send(n: &Notification) -> Result<(), notify_rust::error::Error> {
    notify_rust::Notification::new()
        .appname("chinwag")
        .summary(&n.title)
        .body(&escape(&n.body))
        .icon("internet-chat")
        .hint(notify_rust::Hint::Category("im.received".into()))
        .show()
        .map(drop)
}

/// Shows a notification without blocking the UI. Failures are logged once.
pub fn show(n: Notification) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    tokio::task::spawn_blocking(move || {
        if let Err(e) = send(&n)
            && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            tracing::warn!("desktop notifications unavailable: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    /// Sends a real notification; run with `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn live_notification() {
        super::send(&chinwag_core::store::Notification {
            channel: chinwag_core::Id(1),
            guild: None,
            title: "chinwag test".into(),
            body: "If you can read this, notifications work <3".into(),
        })
        .expect("the notification server accepted it");
    }

    #[test]
    fn escapes_markup() {
        assert_eq!(super::escape("a <b> & c"), "a &lt;b&gt; &amp; c");
    }
}
