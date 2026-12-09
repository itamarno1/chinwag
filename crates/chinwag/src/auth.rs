//! Token storage in the system keyring (Secret Service / GNOME Keyring).

use anyhow::{Context, Result};

const SERVICE: &str = "chinwag";
const ACCOUNT: &str = "discord-token";

pub const ENV_TOKEN: &str = "CHINWAG_TOKEN";

/// Token from `CHINWAG_TOKEN`, if set.
pub fn env_token() -> Option<String> {
    std::env::var(ENV_TOKEN).ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

pub async fn load_token() -> Result<Option<String>> {
    tokio::task::spawn_blocking(|| {
        let entry = keyring::Entry::new(SERVICE, ACCOUNT).context("opening the system keyring")?;
        match entry.get_password() {
            Ok(t) => Ok(Some(t)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(anyhow::Error::new(e).context("reading the token from the keyring")),
        }
    })
    .await?
}

pub async fn save_token(token: String) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let entry = keyring::Entry::new(SERVICE, ACCOUNT).context("opening the system keyring")?;
        entry.set_password(&token).context("saving the token to the keyring")
    })
    .await?
}

pub async fn delete_token() -> Result<()> {
    tokio::task::spawn_blocking(|| {
        let entry = keyring::Entry::new(SERVICE, ACCOUNT).context("opening the system keyring")?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(anyhow::Error::new(e).context("removing the token from the keyring")),
        }
    })
    .await?
}
