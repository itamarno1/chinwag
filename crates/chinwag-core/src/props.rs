//! Client properties ("super properties") and request fingerprint.
//!
//! chinwag presents itself as the Discord web app running in Chrome on Linux,
//! which is the most common way people use Discord on Linux.

use base64::Engine;
use serde_json::{Value, json};

/// Used when the current build number can't be fetched from discord.com.
pub const FALLBACK_BUILD_NUMBER: u64 = 690_964;
/// Chrome major version to report. Stable was 159 in December 2026.
pub const CHROME_MAJOR: u32 = 159;

/// Mod-detection bits in the launch signature; a clean client has them cleared.
const LAUNCH_SIGNATURE_MOD_BITS: [u32; 12] = [119, 108, 100, 91, 84, 75, 61, 55, 48, 38, 24, 11];

#[derive(Debug, Clone)]
pub struct ClientProperties {
    pub user_agent: String,
    pub browser_version: String,
    pub build_number: u64,
    pub locale: String,
    pub timezone: String,
    launch_id: String,
    launch_signature: String,
    heartbeat_session_id: String,
}

impl ClientProperties {
    pub fn new(build_number: u64) -> Self {
        let browser_version = format!("{CHROME_MAJOR}.0.0.0");
        let user_agent = format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{browser_version} Safari/537.36"
        );
        Self {
            user_agent,
            browser_version,
            build_number,
            locale: detect_locale(),
            timezone: iana_time_zone::get_timezone().unwrap_or_else(|_| "UTC".into()),
            launch_id: uuid::Uuid::new_v4().to_string(),
            launch_signature: launch_signature(),
            heartbeat_session_id: uuid::Uuid::new_v4().to_string(),
        }
    }

    /// Builds properties with the live build number (falls back to a known one).
    pub async fn detect() -> Self {
        let ua = Self::new(0).user_agent;
        let build = match std::env::var("CHINWAG_BUILD_NUMBER").ok().and_then(|v| v.parse().ok()) {
            Some(n) => n,
            None => fetch_build_number(&ua).await.unwrap_or_else(|| {
                tracing::warn!("could not fetch build number, using fallback {FALLBACK_BUILD_NUMBER}");
                FALLBACK_BUILD_NUMBER
            }),
        };
        tracing::info!(build, "client build number");
        Self::new(build)
    }

    /// The object sent in `X-Super-Properties` (base64) and when identifying.
    pub fn super_properties(&self) -> Value {
        json!({
            "os": "Linux",
            "browser": "Chrome",
            "device": "",
            "system_locale": self.locale,
            "has_client_mods": false,
            "browser_user_agent": self.user_agent,
            "browser_version": self.browser_version,
            "os_version": "",
            "referrer": "",
            "referring_domain": "",
            "referrer_current": "",
            "referring_domain_current": "",
            "release_channel": "stable",
            "client_build_number": self.build_number,
            "client_event_source": null,
            "client_launch_id": self.launch_id,
            "launch_signature": self.launch_signature,
            "client_heartbeat_session_id": self.heartbeat_session_id,
            "client_app_state": "focused",
        })
    }

    pub fn super_properties_header(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(self.super_properties().to_string())
    }

    /// Properties for the gateway identify payload (adds identify-only fields).
    pub fn identify_properties(&self) -> Value {
        let mut p = self.super_properties();
        p["is_fast_connect"] = json!(false);
        p
    }
}

fn detect_locale() -> String {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(v) = std::env::var(var) {
            let base = v.split(['.', '@']).next().unwrap_or("");
            if base.is_empty() || base == "C" || base == "POSIX" {
                continue;
            }
            return base.replace('_', "-");
        }
    }
    "en-US".into()
}

fn launch_signature() -> String {
    let mask: u128 = LAUNCH_SIGNATURE_MOD_BITS.iter().fold(0, |m, b| m | (1u128 << b));
    let v = uuid::Uuid::new_v4().as_u128() & !mask;
    uuid::Uuid::from_u128(v).to_string()
}

/// Reads the current web client build number from the discord.com/app HTML.
pub async fn fetch_build_number(user_agent: &str) -> Option<u64> {
    crate::ensure_crypto_provider();
    let client =
        reqwest::Client::builder().user_agent(user_agent).timeout(std::time::Duration::from_secs(10)).build().ok()?;
    let html = client.get("https://discord.com/app").send().await.ok()?.text().await.ok()?;
    let marker = "\"BUILD_NUMBER\":\"";
    let start = html.find(marker)? + marker.len();
    let end = start + html[start..].find('"')?;
    html[start..end].parse().ok()
}
