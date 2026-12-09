//! Connectivity probe that needs no account: fetches the build number, calls
//! REST and the gateway with an invalid token and prints what happens.
//! Expected: REST says unauthorized, the gateway sends Hello and then closes
//! with 4004 (authentication failed).

use chinwag_core::{Client, ClientProperties, Error, Event, Http};
use std::sync::Arc;
use std::time::Duration;

#[tokio::main]
async fn main() {
    let props = Arc::new(ClientProperties::detect().await);
    let live = chinwag_core::props::fetch_build_number(&props.user_agent).await;
    println!("build number: {} (live fetch: {live:?})", props.build_number);
    let http = Http::new("invalid.token.for-probing".into(), props).unwrap();
    match http.current_user().await {
        Err(Error::Unauthorized) => println!("REST: unauthorized (expected)"),
        other => println!("REST: unexpected result: {:?}", other.map(|u| u.id)),
    }
    let (client, mut events) = Client::start(http);
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        while let Some(ev) = events.recv().await {
            println!("gateway event: {ev:?}");
            if let Event::Fatal(_) = ev {
                return true;
            }
        }
        false
    })
    .await;
    client.shutdown();
    match result {
        Ok(true) => println!("probe ok: gateway rejected the invalid token as expected"),
        Ok(false) => println!("probe: event stream ended unexpectedly"),
        Err(_) => println!("probe: timed out"),
    }

    // QR login handshake: needs no account, stops once a code is issued.
    let props = Arc::new(ClientProperties::new(0));
    let (_session, mut qr) = chinwag_core::remote_auth::RemoteAuth::start(props);
    match tokio::time::timeout(Duration::from_secs(30), qr.recv()).await {
        Ok(Some(chinwag_core::remote_auth::RemoteAuthEvent::Qr(url))) => {
            println!("remote auth ok: got a QR code URL ({} chars, prefix {})", url.len(), &url[..23])
        }
        other => println!("remote auth: unexpected {other:?}"),
    }
}
